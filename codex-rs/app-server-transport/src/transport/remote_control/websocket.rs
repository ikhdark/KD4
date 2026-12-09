use super::CurrentRemoteControlEnrollment;
use super::client_tracker::ClientStreamKey;
use super::client_tracker::IngressEffect;
use super::client_tracker::IngressTrackerEvent;
use super::client_tracker::OpeningReservations;
use super::client_tracker::PendingClientOpen;
use super::client_tracker::Stopped;
use super::REMOTE_CONTROL_INSTALLATION_ID_HEADER;
use super::RemoteControlEnrollmentLease;
use super::RemoteControlEnrollmentSelection;
use super::RemoteControlLifecycle;
use super::RemoteControlPairingPersistenceKey;
use super::RemoteControlPolicyDecision;
use super::desired_state::RemoteControlDesiredState;
use super::desired_state::acquire_persistence_lock;
use super::desired_state::desired_state_from_persisted_enrollment;
use super::diagnostic_remote_control_url;
use super::policy_admits_current_identity;
use super::protocol::ClientEnvelope;
use super::protocol::ClientEvent;
use super::protocol::ClientId;
use super::protocol::RemoteControlTarget;
use super::protocol::ServerEnvelope;
use super::protocol::StreamId;
use super::protocol::remote_control_user_agent;
use super::remote_control_status_with_connection_status;
use super::same_remote_control_enrollment;
use super::segment::ClientSegmentObservation;
use super::segment::ClientSegmentReassembler;
use super::segment::CompletedClientSegment;
use super::segment::EncodedServerPayload;
use super::segment::REMOTE_CONTROL_SEGMENT_MAX_BYTES;
use super::segment::client_routing_fits;
use super::segment::encode_server_payloads_for_transport;
use crate::transport::ControlReserveSender;
use crate::transport::TransportEvent;
use crate::transport::remote_control::auth::RemoteControlConnectionAuth;
use crate::transport::remote_control::auth::load_remote_control_auth;
use crate::transport::remote_control::auth::recover_remote_control_auth;
use crate::transport::remote_control::client_tracker::ClientTracker;
use crate::transport::remote_control::client_tracker::REMOTE_CONTROL_IDLE_SWEEP_INTERVAL;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use crate::transport::remote_control::enroll::format_headers;
use crate::transport::remote_control::enroll::is_missing_remote_app_server;
use crate::transport::remote_control::enroll::load_persisted_remote_control_enrollment;
use crate::transport::remote_control::enroll::describe_remote_control_error_body;
use crate::transport::remote_control::enroll::persist_remote_control_enrollment;
use crate::transport::remote_control::enroll::response_reports_missing_remote_app_server;
use crate::transport::remote_control::server_api::enroll_remote_control_server_with_client;
use crate::transport::remote_control::server_api::refresh_remote_control_server_with_client;
use axum::http::HeaderValue;
use base64::Engine;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_client::capped_backoff;
use codex_http_client::RouteAwareClientPool;
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use codex_login::AuthManager;
use codex_login::UnauthorizedRecovery;
use codex_login::default_client::default_headers;
use codex_state::StateRuntime;
use codex_utils_rustls_provider::ensure_rustls_crypto_provider;
use futures::SinkExt;
use futures::StreamExt;
use futures::stream::SplitSink;
use futures::stream::SplitStream;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use tracing::info;
use tracing::warn;

pub(super) const REMOTE_CONTROL_PROTOCOL_VERSION: &str = "3";
const REMOTE_CONTROL_SUBSCRIBE_CURSOR_HEADER: &str = "x-codex-subscribe-cursor";
const REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(10);
const REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);
/// Large direct envelopes and reassemblies share one transport-owned decoder.
const INBOUND_DECODE_OFFLOAD_BYTES: usize = 64 * 1024;
const INBOUND_DECODE_QUIESCE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
const REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(1);
const REMOTE_CONTROL_RECONNECT_BACKOFF_CAP: std::time::Duration =
    std::time::Duration::from_secs(30);
const REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);
const REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);
const REMOTE_CONTROL_REPLAY_BATCH_MESSAGES: usize = 64;
const REMOTE_CONTROL_REPLAY_BATCH_TARGET_BYTES: usize = 64 * 1024;


struct BufferedServerEnvelope {
    client_id: ClientId,
    stream_id: StreamId,
    seq_id: u64,
    segment_id: Option<usize>,
    payload: tungstenite::Utf8Bytes,
    buffered_at: std::time::Instant,
    completion: Option<WriteCompletion>,
    delivery_failure: Option<CancellationToken>,
    replay_credit: Arc<super::ReplayCredit>,
    observation: Option<super::protocol::DeliveryObservation>,
}

impl BufferedServerEnvelope {


    fn from_payload(encoded: EncodedServerPayload, completion: Option<WriteCompletion>, delivery_failure: Option<CancellationToken>, replay_credit: Arc<super::ReplayCredit>, message_id: Option<uuid::Uuid>) -> Self {
        let observation = super::protocol::DeliveryObservation::new(&encoded.client_id, &encoded.stream_id, encoded.seq_id, encoded.segment_id)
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
type WriteCompletion = Arc<RemoteWriteCompletion>;

struct RemoteWriteCompletion {
    state: std::sync::Mutex<RemoteWriteCompletionState>,
    delivery_failure: Option<CancellationToken>,
}

struct RemoteWriteCompletionState {
    sender: Option<oneshot::Sender<std::time::Instant>>,
    feed_attempted: bool,
    acknowledged_at: Option<std::time::Instant>,
}

impl RemoteWriteCompletion {
    fn new(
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

    fn mark_feed_attempted(&self) {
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

    fn complete_flushed(&self, flushed_at: std::time::Instant) {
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

struct ScheduledServerFrame {
    payload: tungstenite::Utf8Bytes,
    buffered_at: std::time::Instant,
    completion: Option<WriteCompletion>,
    delivery_failure: Option<CancellationToken>,
    replay_credit: Arc<super::ReplayCredit>,
    segment_id: Option<usize>,
    observation: Option<super::protocol::DeliveryObservation>,
}

// Logical and encoded output custody survives a socket worker's cancellation.
// Existing per-lane count and byte credits bound even a fully staged input queue.
struct ServerEventReceiver {
    receiver: mpsc::Receiver<super::QueuedServerEnvelope>,
    status: mpsc::Receiver<super::QueuedServerEnvelope>,
    queued: VecDeque<super::QueuedServerEnvelope>,
    encoding: [Option<PendingServerEncoding>; 2],
    capacity_recovery_requested: bool,
}

const QUICK_ENCODING: usize = 0;
const BULK_ENCODING: usize = 1;
// Bound each encoder-to-replay channel to one frame. Dropping its receiver
// at transport retirement also wakes any blocked blocking producer.
const ENCODED_FRAME_CHANNEL_CAPACITY: usize = 1;

type EncodedServerFrame = (EncodedServerPayload, usize);

impl ServerEventReceiver {
    fn try_recv(&mut self) -> Result<super::QueuedServerEnvelope, mpsc::error::TryRecvError> {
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
                .saturating_add(super::segment::server_routing_bytes(key.0, key.1))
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
            if !matches!(queued.event, super::protocol::ServerEvent::Pong { status: super::protocol::PongStatus::Unknown })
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

struct PendingServerEncoding {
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
    replay_credit: Arc<super::ReplayCredit>,
}

impl PendingServerEncoding {
    fn start(
        queued: super::QueuedServerEnvelope,
        key: (ClientId, StreamId),
        seq_id: u64,
        encoding_admission: Arc<Semaphore>,
        socket_generation: Option<uuid::Uuid>,
    ) -> Self {
        let envelope = ServerEnvelope {
            event: queued.event, client_id: queued.client_id, stream_id: queued.stream_id, seq_id,
        };
        let observation = super::protocol::DeliveryObservation::new(
            &envelope.client_id, &envelope.stream_id, seq_id, None,
        ).map(|observation| observation.with_message_id(queued.message_observation_id));
        let encoding_attempt_id = observation.as_ref().map(|_| uuid::Uuid::now_v7());
        if let Some(observation) = &observation {
            let mut facts = match &envelope.event {
                super::protocol::ServerEvent::ServerMessage { message } => super::protocol::response_observation(message),
                super::protocol::ServerEvent::Pong { .. } => serde_json::json!({"message_kind":"transport_control","message_category":"pong"}),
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
                        "outcome": if result.is_ok() { "ok" } else { "encode_error" },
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
        if let Some(encoding) = encoding {
            if encoding.ready.is_none() {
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
                warn!(client_id = %self.key.0.0, stream_id = %self.key.1.0, %error,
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

fn journal_ns(at: std::time::Instant) -> Option<u64> {
    u64::try_from(codex_protocol::timing::process_monotonic_ns_at(at)?).ok()
}

struct FedFrameObservation {
    delivery: super::protocol::DeliveryObservation,
    buffered_at: std::time::Instant,
    feed_started: std::time::Instant,
    feed_done: std::time::Instant,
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
                self.record_not_flushed("sink_error", returned_at, error_class);
            }
            (_, None) => {
                // writer_operation returns Ok without polling to completion on
                // cancellation; the other way to end without a sink result is timeout.
                let outcome = if result.is_err() {
                    "timed_out"
                } else if self.started_at.is_some() {
                    "cancelled_during_flush"
                } else {
                    "cancelled_before_flush_poll"
                };
                self.record_not_flushed(outcome, std::time::Instant::now(), None);
            }
        }
    }

    fn record_not_flushed(
        &self,
        outcome: &'static str,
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
            self.record_not_flushed("writer_future_dropped", std::time::Instant::now(), None);
        }
    }
}

fn observe_socket(generation: Option<uuid::Uuid>, kind: &str, mut facts: serde_json::Value) {
    if let Some(generation) = generation {
        facts["socket_generation"] = generation.to_string().into();
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }
}

fn websocket_error_class(error: &tungstenite::Error) -> &'static str {
    match error {
        tungstenite::Error::Io(_) => "io",
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => "closed",
        tungstenite::Error::Tls(_) => "tls",
        tungstenite::Error::Capacity(_) => "capacity",
        tungstenite::Error::Protocol(_) => "protocol",
        tungstenite::Error::WriteBufferFull(_) => "write_buffer_full",
        tungstenite::Error::Utf8(_) => "utf8",
        tungstenite::Error::Http(_) => "http",
        tungstenite::Error::HttpFormat(_) => "http_format",
        _ => "other",
    }
}

// Stages only diagnostic data; replay custody and completion stay with the ACK
// transition. The reader emits in removal order before handling another delivery.
struct AckObservation {
    delivery: super::protocol::DeliveryObservation,
    receive_boundary: Option<(uuid::Uuid, u128, u128)>,
}

impl AckObservation {
    fn record_all(observations: Vec<Self>) {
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

struct BoundedOutboundBuffer {
    buffer_by_stream: HashMap<(ClientId, StreamId), VecDeque<BufferedServerEnvelope>>,
    used_tx: watch::Sender<usize>,
    // New routes after capacity rollover must not reuse an ACK sequence
    // from a retired generation, even if the relay reuses their route IDs.
    sequence_floor: u64,
    // Coalesce cancellations independently from normal frame/ACK changes.
    retired_tx: watch::Sender<()>,
}

impl BoundedOutboundBuffer {
    fn new() -> (Self, watch::Receiver<usize>) {
        let (used_tx, used_rx) = watch::channel(0);
        let buffer = Self {
            buffer_by_stream: HashMap::new(),
            used_tx,
            sequence_floor: 1,
            retired_tx: watch::channel(()).0,
        };
        (buffer, used_rx)
    }


    fn reap_retired(&mut self) {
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

    fn insert_encoded(&mut self, server_envelope: BufferedServerEnvelope) {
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


type ClientIngressWork = (
    ClientEnvelope,
    Option<Arc<str>>,
    Option<usize>,
    oneshot::Sender<Result<bool, super::client_tracker::Stopped>>,
    oneshot::Receiver<()>,
);

struct PendingClientDelivery {
    delivery: ClientDeliveryMetadata,
    completed_id: Option<u64>,
    ordinal: usize,
    completion: oneshot::Receiver<Result<bool, super::client_tracker::Stopped>>,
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

type IngressKey = (ClientId, Option<StreamId>);
type IngressReceipts = (
    oneshot::Sender<Result<bool, Stopped>>,
    oneshot::Receiver<()>,
    Option<Arc<AtomicBool>>,
);

fn ingress_keys_conflict(left: &IngressKey, right: &IngressKey) -> bool {
    left.0 == right.0 && (left.1.is_none() || right.1.is_none() || left.1 == right.1)
}

fn ingress_generation_boundary(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected) || ingress_is_initialize(event)
}

fn ingress_is_initialize(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ClientMessage {
            message: codex_app_server_protocol_types::JSONRPCMessage::Request(request),
        } if request.method == "initialize")
}

type IngressCommit = futures::future::BoxFuture<'static, (IngressKey, bool)>;
type IngressOpen = futures::future::BoxFuture<'static, (
    IngressKey, Box<PendingClientOpen>, IngressReceipts, Result<(), Stopped>,
)>;

fn complete_ingress(
    tracker: &ClientTracker,
    key: IngressKey,
    receipts: IngressReceipts,
    uncommitted: &mut HashMap<IngressKey, usize>,
    commits: &futures::stream::FuturesUnordered<IngressCommit>,
) {
    let (complete, committed, admitted) = receipts;
    if let Some(admitted) = admitted {
        // Linearize with application admission, not with the later reader receipt.
        admitted.store(true, Ordering::Release);
    }
    let _ = complete.send(Ok(tracker.contains_client_stream(&key.0, key.1.as_ref())));
    *uncommitted.entry(key.clone()).or_default() += 1;
    commits.push(Box::pin(async move { (key, committed.await.is_ok()) }));
}

async fn retire_ingress_stream(
    tracker: &mut ClientTracker,
    state: &Mutex<WebsocketState>,
    key: &ClientStreamKey,
    reason: &'static str,
) {
    let mut state = state.lock().await;
    state.client_segment_reassembler.invalidate_stream(&key.0, &key.1);
    state.invalidate_client_message_stream(&key.0, &key.1);
    tracker.close_client(key, reason);
}

#[expect(clippy::await_holding_invalid_type, reason = "one ingress owner serializes client lifecycle; transport waits are polled independently")]
async fn run_client_ingress(
    tracker: Arc<Mutex<ClientTracker>>,
    state: Arc<Mutex<WebsocketState>>,
    mut ingress: mpsc::Receiver<ClientIngressWork>,
    ready: oneshot::Sender<()>,
    shutdown: CancellationToken,
) {
    let mut tracker = tracker.lock().await;
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        tracker.record_already_stopped_writers();
        let stopped = tracker.stopped_writers().iter().cloned().collect::<Vec<_>>();
        if stopped.is_empty() {
            break;
        }
        for key in stopped {
            retire_ingress_stream(&mut tracker, &state, &key, "outbound_stopped").await;
        }
        // The state lock may have yielded to other writers while we retired
        // this batch. Recheck before exposing the new reader to replay.
    }
    if ready.send(()).is_err() {
        return;
    }
    let mut idle_sweep = tokio::time::interval(REMOTE_CONTROL_IDLE_SWEEP_INTERVAL);
    idle_sweep.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut queued = VecDeque::<(IngressKey, ClientIngressWork)>::new();
    let mut waiting_to_open = Vec::<(IngressKey, Box<PendingClientOpen>, IngressReceipts)>::new();
    let mut opening = std::collections::HashSet::<IngressKey>::new();
    let mut closing = HashMap::<ClientStreamKey, (IngressKey, IngressReceipts)>::new();
    let mut opens = futures::stream::FuturesUnordered::<IngressOpen>::new();
    let mut commits = futures::stream::FuturesUnordered::<IngressCommit>::new();
    let mut uncommitted = HashMap::<IngressKey, usize>::new();
    let mut reservations = OpeningReservations::default();
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        loop {
            let stopped = tracker.stopped_writers().iter().find(|(client, stream)| {
                !uncommitted.keys().any(|(other, other_stream)| {
                    other == client && other_stream.as_ref().is_none_or(|current| current == stream)
                })
            }).cloned();
            let Some(key) = stopped else { break };
            // The tracker deletes the retirement only with the route, after
            // the state lock. Cancellation before that point leaves it intact.
            retire_ingress_stream(&mut tracker, &state, &key, "outbound_stopped").await;
        }
        let mut index = 0;
        while index < waiting_to_open.len() {
            let key = &waiting_to_open[index].1.key;
            if tracker.cleanup_pending(&key.0, Some(&key.1)) {
                index += 1;
                continue;
            }
            let (key, open, receipts) = waiting_to_open.swap_remove(index);
            opens.push(Box::pin(async move {
                let result = open.send_open().await;
                (key, open, receipts, result)
            }));
        }
        // Hold wire order only where work aliases the same logical stream.
        // Ordinary forwards use the transport's nonwaiting admission; a
        // blocked lifecycle send or cursor commit must not sit in their way.
        if let Some(index) = queued.iter().enumerate().position(|(index, (key, (envelope, _, _, _, _)))| {
            !opening.iter().any(|other| ingress_keys_conflict(key, other))
                && !tracker.cleanup_pending(&key.0, key.1.as_ref())
                && !tracker.stopped_writers().iter().any(|(client, stream)| {
                    &key.0 == client && key.1.as_ref().is_none_or(|current| current == stream)
                })
                && (!ingress_is_initialize(&envelope.event) || tracker.can_start_initialize())
                && (!ingress_generation_boundary(&envelope.event)
                    || !uncommitted.keys().any(|other| ingress_keys_conflict(key, other)))
                && !queued.iter().take(index).any(|(other, _)| ingress_keys_conflict(key, other))
        })
            && let Some((key, (envelope, initialize_cursor, message_bytes, completed, committed))) = queued.remove(index)
        {
            if matches!(&envelope.event, ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected)
                && key.1.is_none()
                && let Some(stream) = tracker.legacy_stream_id(&key.0)
            {
                // The owner resolves the streamless close before removing its
                // route; later explicit traffic observes the close barrier.
                let mut state = state.lock().await;
                state.client_segment_reassembler.invalidate_stream(&key.0, stream);
                state.invalidate_client_message_stream(&key.0, stream);
            }
            let admitted = if let Some(cursor) = envelope.cursor.as_deref() {
                state.lock().await.client_segment_reassembler.replay.admission(cursor)
            } else {
                None
            };
            let receipts = (completed, committed, admitted);
            match tracker.handle_message(envelope, initialize_cursor, message_bytes, &reservations) {
                Ok(IngressEffect::Ready) =>
                    complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits),
                Ok(IngressEffect::Closing(stream)) => { closing.insert(stream, (key, receipts)); }
                Ok(IngressEffect::Opening(open)) => {
                    reservations.streams += open.reservations.streams;
                    reservations.identities += open.reservations.identities;
                    reservations.bytes += open.reservations.bytes;
                    opening.insert(key.clone());
                    waiting_to_open.push((key, open, receipts));
                }
                Err(error) => {
                    let _ = receipts.0.send(Err(error));
                    return;
                }
            }
            continue;
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            next = ingress.recv() => {
                let Some((envelope, initialize_cursor, message_bytes, completed, committed)) = next else { return };
                let key = (envelope.client_id.clone(), envelope.stream_id.clone());
                queued.push_back((key, (envelope, initialize_cursor, message_bytes, completed, committed)));
            }
            result = tracker.bookkeep_ingress() => match result {
                Ok(IngressTrackerEvent::Closed(stream)) => {
                    if let Some((key, receipts)) = closing.remove(&stream) {
                        complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits);
                    }
                }
                Ok(IngressTrackerEvent::WriterStopped) => {}
                Err(Stopped) => return,
            },
            Some((key, open, receipts, result)) = opens.next() => {
                opening.remove(&key);
                reservations.streams -= open.reservations.streams;
                reservations.identities -= open.reservations.identities;
                reservations.bytes -= open.reservations.bytes;
                let result = match result {
                    Ok(()) => tracker.finish_open(*open),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits),
                    Err(error) => {
                        let _ = receipts.0.send(Err(error));
                        return;
                    }
                }
            }
            Some((key, committed)) = commits.next() => {
                if !committed { return; }
                if let Some(count) = uncommitted.get_mut(&key) {
                    *count -= 1;
                    if *count == 0 { uncommitted.remove(&key); }
                }
            }
            _ = idle_sweep.tick() => {
                // Linearize ACK publication and expiry without asking the
                // reader to wait for backpressured stream lifecycle work.
                let mut state = state.lock().await;
                for (key, activity_at) in std::mem::take(&mut state.last_ack_activity_by_stream) {
                    tracker.record_ack_activity(&key, activity_at);
                }
                for key in tracker.expired_client_keys() {
                    if let Some(activity) = state.client_segment_reassembler.chunk_activity(&key) {
                        tracker.record_ack_activity(&key, activity);
                    }
                }
                for (client, stream) in tracker.expired_client_keys() {
                    let key = (client.clone(), Some(stream.clone()));
                    if uncommitted.keys().any(|other| ingress_keys_conflict(&key, other)) {
                        continue;
                    }
                    state.client_segment_reassembler.invalidate_stream(&client, &stream);
                    state.invalidate_client_message_stream(&client, &stream);
                    tracker.close_client(&(client, stream), "idle_expired");
                }
            }
        }
    }
}

struct WebsocketState {
    outbound_buffer: BoundedOutboundBuffer,
    subscribe_cursor: Option<String>,
    next_seq_id_by_stream: HashMap<(ClientId, StreamId), u64>,
    last_ack_activity_by_stream: HashMap<(ClientId, StreamId), tokio::time::Instant>,
    client_segment_reassembler: ClientSegmentReassembler,
    inbound_decode: Arc<InboundDecodeOwner>,
    encoding_admission: [Arc<Semaphore>; 2],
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
            warn!(
                client_id = client_envelope.client_id.0.as_str(),
                "dropping oversized segmented remote-control client envelope"
            );
            // Keep previously accepted prefixes and completed replay custody.
            return ClientSegmentObservation::Dropped;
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

    fn record_ack(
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

    fn invalidate_client_message_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.last_ack_activity_by_stream.remove(&(client_id.clone(), stream_id.clone()));
    }

}

#[derive(Default)]
struct ConnectorPreparation {
    ready: Option<WebSocketConnector>,
    task: Option<tokio::task::JoinHandle<io::Result<WebSocketConnector>>>,
}

pub(crate) struct RemoteControlWebsocket {
    remote_control_url: String,
    installation_id: String,
    server_name: String,
    remote_control_target: Option<RemoteControlTarget>,
    state_db: Option<Arc<StateRuntime>>,
    auth_manager: Arc<AuthManager>,
    status_publisher: RemoteControlStatusPublisher,
    shutdown_token: CancellationToken,
    reconnect_attempt: u64,
    auth_recovery: UnauthorizedRecovery,
    auth_change_rx: watch::Receiver<u64>,
    current_enrollment: CurrentRemoteControlEnrollment,
    transport_enrollment: Option<RemoteControlEnrollment>,
    pairing_persistence_key: RemoteControlPairingPersistenceKey,
    client_tracker: Arc<Mutex<ClientTracker>>,
    state: Arc<Mutex<WebsocketState>>,
    server_event_rx: Arc<Mutex<ServerEventReceiver>>,
    used_rx: watch::Receiver<usize>,
    desired_state_tx: Arc<watch::Sender<RemoteControlDesiredState>>,
    desired_state_rx: watch::Receiver<RemoteControlDesiredState>,
    desired_state_persistence_lock: Arc<Semaphore>,
    http_clients: RouteAwareClientPool,
    connector_preparation: Mutex<ConnectorPreparation>,
    policy_rx: watch::Receiver<RemoteControlPolicyDecision>,
}

pub(crate) struct RemoteControlWebsocketConfig {
    pub(crate) remote_control_url: String,
    pub(crate) installation_id: String,
    pub(crate) remote_control_target: Option<RemoteControlTarget>,
    pub(crate) server_name: String,
    pub(crate) http_clients: RouteAwareClientPool,
}

pub(super) struct RemoteControlAuthContext<'a> {
    auth_manager: &'a Arc<AuthManager>,
    auth_recovery: &'a mut UnauthorizedRecovery,
    auth_change_rx: &'a mut watch::Receiver<u64>,
}

struct RemoteControlEnrollmentAuthContext<'a, 'b> {
    auth: &'a RemoteControlConnectionAuth,
    recovery: &'a mut RemoteControlAuthContext<'b>,
}

enum ConnectOutcome {
    Connected(Box<WebSocketConnection>, Option<uuid::Uuid>),
    Disabled,
    Shutdown,
}

#[derive(Debug)]
struct RemoteControlStateRepaired(String);

impl std::fmt::Display for RemoteControlStateRepaired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for RemoteControlStateRepaired {}

fn state_repaired_error(message: String) -> io::Error {
    io::Error::other(RemoteControlStateRepaired(message))
}

fn take_repaired_retry(err: &io::Error, available: &mut bool) -> bool {
    if *available && matches!(err.get_ref(), Some(err) if err.is::<RemoteControlStateRepaired>()) {
        *available = false;
        return true;
    }
    false
}

#[derive(Debug, Clone, Copy)]
enum ConnectionEndReason {
    Shutdown,
    Disabled,
    EnabledWatchClosed,
    AuthChanged,
    SelectionChanged,
    CapacityRollover,
    ConnectionWorkerStopped,
}

pub(super) struct RemoteControlChannels {
    pub(super) transport_event_tx: ControlReserveSender<TransportEvent>,
    pub(super) status_publisher: RemoteControlStatusPublisher,
    pub(super) current_enrollment: CurrentRemoteControlEnrollment,
    pub(super) pairing_persistence_key: RemoteControlPairingPersistenceKey,
    pub(super) desired_state_persistence_lock: Arc<Semaphore>,
    pub(super) policy_rx: watch::Receiver<RemoteControlPolicyDecision>,
}

#[derive(Clone)]
pub(super) struct RemoteControlStatusPublisher {
    tx: watch::Sender<RemoteControlStatusChangedNotification>,
}

impl RemoteControlStatusPublisher {
    pub(super) fn new(tx: watch::Sender<RemoteControlStatusChangedNotification>) -> Self {
        Self { tx }
    }

    fn status(&self) -> RemoteControlStatusChangedNotification {
        self.tx.borrow().clone()
    }

    fn publish_status(&self, connection_status: RemoteControlConnectionStatus) {
        let mut status_change = None;
        self.tx.send_if_modified(|status| {
            let next_status =
                remote_control_status_with_connection_status(status, connection_status);
            if *status == next_status {
                return false;
            }

            status_change = Some((status.clone(), next_status.clone()));
            *status = next_status;
            true
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                previous_status = ?previous_status.status,
                next_status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket status changed"
            );
        }
    }

    fn publish_connected(&self, enrollment: &RemoteControlEnrollment) {
        self.tx.send_if_modified(|status| {
            if status.status == RemoteControlConnectionStatus::Disabled {
                return false;
            }
            status.status = RemoteControlConnectionStatus::Connected;
            status.environment_id = Some(enrollment.environment_id.clone());
            true
        });
    }

    fn publish_connection_stopped(&self, selection_changed: bool) {
        // Compare and update under the watch lock so a concurrent disable or
        // policy/auth error cannot be overwritten by a late worker completion.
        self.tx.send_if_modified(|status| {
            if status.status != RemoteControlConnectionStatus::Connected {
                return false;
            }
            *status = remote_control_status_with_connection_status(
                status,
                RemoteControlConnectionStatus::Connecting,
            );
            if selection_changed {
                status.environment_id = None;
            }
            true
        });
    }

    pub(super) fn publish_environment_id(&self, environment_id: Option<String>) {
        let mut status_change = None;
        self.tx.send_if_modified(|status| {
            if status.status == RemoteControlConnectionStatus::Disabled {
                return false;
            }
            let next_status = RemoteControlStatusChangedNotification {
                status: status.status,
                server_name: status.server_name.clone(),
                installation_id: status.installation_id.clone(),
                environment_id,
            };
            if *status == next_status {
                return false;
            }

            status_change = Some((status.clone(), next_status.clone()));
            *status = next_status;
            true
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket environment changed"
            );
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RemoteControlConnectOptions<'a> {
    installation_id: &'a str,
    server_name: &'a str,
    subscribe_cursor: Option<(&'a RemoteControlEnrollment, &'a str)>,
    app_server_client_name: Option<&'a str>,
    desired_state_tx: &'a watch::Sender<RemoteControlDesiredState>,
    desired_state_persistence_lock: &'a Arc<Semaphore>,
    http_clients: &'a RouteAwareClientPool,
    connector_preparation: &'a Mutex<ConnectorPreparation>,
    request_state: &'a super::RemoteControlEnrollmentState,
    /// Managed-requirements decision that must admit the current identity before any backend
    /// contact for its account.
    policy: &'a watch::Receiver<RemoteControlPolicyDecision>,
}

impl RemoteControlWebsocket {
    pub(crate) fn new(
        config: RemoteControlWebsocketConfig,
        state_db: Option<Arc<StateRuntime>>,
        auth_manager: Arc<AuthManager>,
        channels: RemoteControlChannels,
        shutdown_token: CancellationToken,
        desired_state_tx: Arc<watch::Sender<RemoteControlDesiredState>>,
    ) -> Self {
        let shutdown_token = shutdown_token.child_token();
        let (server_event_tx, server_event_rx) = mpsc::channel(super::CHANNEL_CAPACITY);
        let (server_status_tx, server_status_rx) = mpsc::channel(super::STATUS_REPLAY_SLOTS);
        let (outbound_buffer, used_rx) = BoundedOutboundBuffer::new();
        let client_tracker = ClientTracker::new(
            server_event_tx,
            server_status_tx,
            channels.transport_event_tx,
            outbound_buffer.retired_tx.clone(),
            &shutdown_token,
        );
        let auth_recovery = auth_manager.unauthorized_recovery();
        let auth_change_rx = auth_manager.auth_change_receiver();

        let desired_state_rx = desired_state_tx.subscribe();
        Self {
            remote_control_url: config.remote_control_url,
            installation_id: config.installation_id,
            server_name: config.server_name,
            remote_control_target: config.remote_control_target,
            state_db,
            auth_manager,
            status_publisher: channels.status_publisher,
            shutdown_token,
            reconnect_attempt: 0,
            auth_recovery,
            auth_change_rx,
            current_enrollment: channels.current_enrollment,
            transport_enrollment: None,
            pairing_persistence_key: channels.pairing_persistence_key,
            client_tracker: Arc::new(Mutex::new(client_tracker)),
            state: Arc::new(Mutex::new(WebsocketState {
                outbound_buffer,
                subscribe_cursor: None,
                next_seq_id_by_stream: HashMap::new(),
                last_ack_activity_by_stream: HashMap::new(),
                client_segment_reassembler: ClientSegmentReassembler::default(),
                inbound_decode: Arc::default(),
                encoding_admission: std::array::from_fn(|_| Arc::new(Semaphore::new(1))),
            })),
            server_event_rx: Arc::new(Mutex::new(ServerEventReceiver {
                receiver: server_event_rx,
                status: server_status_rx,
                queued: VecDeque::new(),
                encoding: [None, None],
                capacity_recovery_requested: false,
            })),
            used_rx,
            desired_state_tx,
            desired_state_rx,
            desired_state_persistence_lock: channels.desired_state_persistence_lock,
            http_clients: config.http_clients,
            connector_preparation: Mutex::new(ConnectorPreparation::default()),
            policy_rx: channels.policy_rx,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "remote-control client shutdown must serialize tracker state"
    )]
    pub(crate) async fn run(
        mut self,
        app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    ) {
        info!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            initial_desired_state = ?*self.desired_state_rx.borrow(),
            "app-server remote control websocket loop started"
        );
        let app_server_client_name = match self
            .wait_for_app_server_client_name(app_server_client_name_rx)
            .await
        {
            Ok(app_server_client_name) => app_server_client_name,
            Err(_) => {
                warn!(
                    remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                    installation_id = %self.installation_id,
                    server_name = %self.server_name,
                    shutdown_requested = self.shutdown_token.is_cancelled(),
                    "app-server remote control websocket loop stopped before client name was ready"
                );
                self.client_tracker.lock().await.shutdown().await;
                return;
            }
        };
        self.pairing_persistence_key
            .send_replace(app_server_client_name.clone());
        loop {
            if !self.wait_for_startup_or_enablement().await {
                info!(
                    remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                    installation_id = %self.installation_id,
                    server_name = %self.server_name,
                    shutdown_requested = self.shutdown_token.is_cancelled(),
                    current_status = ?self.status_publisher.status().status,
                    "app-server remote control websocket loop exiting while waiting for enablement"
                );
                break;
            }

            let lifecycle = self.current_enrollment.lifecycle();
            let desired_state = *self.desired_state_rx.borrow();
            if desired_state == RemoteControlDesiredState::Unknown {
                if !self.resolve_unknown_desired_state(app_server_client_name.as_deref()).await {
                    break;
                }
                continue;
            }
            if !desired_state.is_enabled() {
                continue;
            }

            let status = self.status_publisher.status();
            info!(
                remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                reconnect_attempt = self.reconnect_attempt.saturating_add(1),
                current_status = ?status.status,
                environment_id = ?status.environment_id,
                "starting app-server remote control websocket connection cycle"
            );
            let shutdown_token = self.shutdown_token.child_token();
            let (websocket_connection, socket_generation) = match self
                .connect(&shutdown_token, app_server_client_name.as_deref())
                .await
            {
                ConnectOutcome::Connected(websocket_connection, generation) => (*websocket_connection, generation),
                ConnectOutcome::Disabled => {
                    self.retire_transport().await;
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Disabled);
                    continue;
                }
                ConnectOutcome::Shutdown => break,
            };

            let connection_end_reason = self
                .run_connection(websocket_connection, shutdown_token, socket_generation, lifecycle)
                .await;
            let status = self.status_publisher.status();
            info!(
                remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                connection_end_reason = ?connection_end_reason,
                current_status = ?status.status,
                environment_id = ?status.environment_id,
                desired_state = ?*self.desired_state_rx.borrow(),
                "app-server remote control websocket connection cycle ended"
            );
            if !self.wait_to_reconnect_after(connection_end_reason, socket_generation).await {
                break;
            }
        }

        self.retire_transport().await;
        self.client_tracker.lock().await.shutdown().await;
        info!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            shutdown_requested = self.shutdown_token.is_cancelled(),
            "app-server remote control websocket loop exited"
        );
    }

    async fn wait_to_reconnect_after(
        &mut self,
        connection_end_reason: ConnectionEndReason,
        socket_generation: Option<uuid::Uuid>,
    ) -> bool {
        let Some(reconnect_delay) = reconnect_delay_after_connection_end(
            connection_end_reason,
            &mut self.reconnect_attempt,
        ) else {
            return true;
        };
        observe_socket(
            socket_generation,
            "mobile_socket_reconnect_scheduled",
            serde_json::json!({
                "reason": format!("{connection_end_reason:?}"),
                "retry_delay_ms": u64::try_from(reconnect_delay.as_millis()).ok(),
            }),
        );
        warn!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            reconnect_delay = ?reconnect_delay,
            "remote control websocket connection stopped; delaying reconnect"
        );
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                self.auth_recovery = self.auth_manager.unauthorized_recovery();
                true
            }
            () = wait_for_policy_change(&mut self.policy_rx) => true,
            _ = tokio::time::sleep(reconnect_delay) => true,
        }
    }

    async fn wait_for_app_server_client_name(
        &self,
        app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    ) -> Result<Option<String>, ()> {
        match app_server_client_name_rx {
            Some(app_server_client_name_rx) => {
                tokio::select! {
                    _ = self.shutdown_token.cancelled() => Err(()),
                    app_server_client_name = app_server_client_name_rx => match app_server_client_name {
                        Ok(app_server_client_name) => Ok(Some(app_server_client_name)),
                        Err(_) => Err(()),
                    },
                }
            }
            None => Ok(None),
        }
    }

    pub(super) async fn resolve_unknown_desired_state(
        &mut self,
        app_server_client_name: Option<&str>,
    ) -> bool {
        let remote_control_target = match super::protocol::normalize_remote_control_url(
            &self.remote_control_url,
        ) {
            Ok(remote_control_target) => remote_control_target,
            Err(err) => {
                warn!(
                    "remote control preference cannot be resolved because the URL is invalid: {err}"
                );
                self.transition_unknown_to(RemoteControlDesiredState::Disabled);
                return true;
            }
        };
        self.remote_control_target = Some(remote_control_target.clone());
        let Some(state_db) = self.state_db.clone() else {
            self.transition_unknown_to(RemoteControlDesiredState::Disabled);
            return true;
        };

        let mut retry_attempt = 0;
        loop {
            if !matches!(
                *self.desired_state_rx.borrow(),
                RemoteControlDesiredState::Unknown
            ) {
                return true;
            }
            let auth = match load_remote_control_auth(&self.auth_manager).await {
                Ok(auth) => auth,
                Err(err) => {
                    info!(
                        error = %err,
                        "waiting to resolve remote control preference until authentication is available"
                    );
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let mut current_enrollment = self.current_enrollment.lock().await;
            let enrollment = match state_db
                .get_remote_control_enrollment(
                    &remote_control_target.websocket_url,
                    &auth.account_id,
                    app_server_client_name,
                )
                .await
            {
                Ok(enrollment) => enrollment,
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to resolve persisted remote control preference; retrying"
                    );
                    drop(current_enrollment);
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let desired_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
            if desired_state.is_enabled()
                && matches!(
                    *self.desired_state_rx.borrow(),
                    RemoteControlDesiredState::Unknown
                )
            {
                *current_enrollment = enrollment.map(|record| {
                    RemoteControlEnrollment::from_persisted(&remote_control_target, record)
                });
            }
            drop(current_enrollment);
            self.transition_unknown_to(desired_state);
            return true;
        }
    }

    fn transition_unknown_to(&self, desired_state: RemoteControlDesiredState) {
        self.desired_state_tx.send_if_modified(|state| {
            if !matches!(*state, RemoteControlDesiredState::Unknown) {
                return false;
            }
            *state = desired_state;
            true
        });
    }

    /// Auth published by this process retries at once. The capped backoff still
    /// notices credentials written elsewhere, as the connect loop does, without
    /// reloading auth every second for a session that never signs in.
    async fn wait_for_preference_resolution_retry(&mut self, retry_attempt: &mut u64) -> bool {
        // Keep the existing polling cadence for preference resolution.
        let retry_number = (*retry_attempt).max(1);
        let retry_delay = advance_reconnect_delay(retry_attempt, retry_number);
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.changed() => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                *retry_attempt = 0;
                changed.is_ok()
            }
            _ = tokio::time::sleep(retry_delay) => true,
        }
    }

    async fn wait_for_startup_or_enablement(&mut self) -> bool {
        if !self.desired_state_rx.borrow().is_enabled() {
            self.retire_transport().await;
        }
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            desired_state = self.desired_state_rx.wait_for(|state| {
                *state == RemoteControlDesiredState::Unknown || state.is_enabled()
            }) => desired_state.is_ok(),
        }
    }

    async fn connect(
        &mut self,
        shutdown_token: &CancellationToken,
        app_server_client_name: Option<&str>,
    ) -> ConnectOutcome {
        self.status_publisher
            .publish_status(RemoteControlConnectionStatus::Connecting);
        let remote_control_target = match self.remote_control_target.as_ref() {
            Some(remote_control_target) => remote_control_target.clone(),
            None => match super::protocol::normalize_remote_control_url(&self.remote_control_url) {
                Ok(remote_control_target) => {
                    self.remote_control_target = Some(remote_control_target.clone());
                    remote_control_target
                }
                Err(err) => {
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Errored);
                    warn!("remote control is enabled but the URL is invalid: {err}");
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return ConnectOutcome::Shutdown,
                        changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            return ConnectOutcome::Disabled;
                        }
                    }
                }
            },
        };

        let mut repaired_retry_available = true;
        loop {
            // Mark the decision seen before this attempt checks it, so a decision recorded later
            // wakes an attempt held for managed requirements.
            self.policy_rx.mark_unchanged();
            let subscribe_cursor = self.state.lock().await.subscribe_cursor.clone();
            let enrollment = self.current_enrollment.snapshot();
            info!(
                websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                reconnect_attempt = self.reconnect_attempt.saturating_add(1),
                has_enrollment = enrollment.is_some(),
                server_id = ?enrollment.as_ref().map(|enrollment| enrollment.server_id.as_str()),
                environment_id = ?enrollment.as_ref().map(|enrollment| enrollment.environment_id.as_str()),
                subscribe_cursor_present = subscribe_cursor.is_some(),
                app_server_client_name = ?app_server_client_name,
                "connecting to app-server remote control websocket"
            );
            let connect_options = RemoteControlConnectOptions {
                installation_id: &self.installation_id,
                server_name: &self.server_name,
                subscribe_cursor: self
                    .transport_enrollment
                    .as_ref()
                    .zip(subscribe_cursor.as_deref()),
                app_server_client_name,
                desired_state_tx: &self.desired_state_tx,
                desired_state_persistence_lock: &self.desired_state_persistence_lock,
                http_clients: &self.http_clients,
                connector_preparation: &self.connector_preparation,
                request_state: &self.current_enrollment,
                policy: &self.policy_rx,
            };
            let auth_context = RemoteControlAuthContext {
                auth_manager: &self.auth_manager,
                auth_recovery: &mut self.auth_recovery,
                auth_change_rx: &mut self.auth_change_rx,
            };
            let mut disabled_rx = self.desired_state_rx.clone();
            let socket_generation = codex_protocol::timing::observations::enabled().then(uuid::Uuid::now_v7);
            observe_socket(socket_generation, "mobile_socket_connect_attempt", serde_json::json!({}));
            let cancel_attempt = |reason| {
                if socket_generation.is_some() {
                    observe_socket(
                        socket_generation,
                        "mobile_socket_connect_cancelled",
                        serde_json::json!({"reason": reason}),
                    );
                }
            };
            let connect_result = tokio::select! {
                _ = shutdown_token.cancelled() => {
                    cancel_attempt("shutdown");
                    return ConnectOutcome::Shutdown;
                }
                changed = disabled_rx.wait_for(|state| !state.is_enabled()) => {
                    if changed.is_err() {
                        cancel_attempt("state_channel_closed");
                        return ConnectOutcome::Shutdown;
                    }
                    cancel_attempt("disabled");
                    return ConnectOutcome::Disabled;
                }
                connect_result = async {
                    connect_remote_control_websocket(
                        &remote_control_target,
                        self.state_db.as_deref(),
                        auth_context,
                        &self.current_enrollment,
                        connect_options,
                        &self.status_publisher,
                        socket_generation,
                    )
                    .await
                } => connect_result,
            };

            match connect_result {
                Ok((websocket_connection, response, enrollment)) => {
                    if self.transport_enrollment.as_ref().is_some_and(|previous| {
                        !same_remote_control_enrollment(previous, &enrollment)
                    }) {
                        self.retire_transport().await;
                    }
                    if !self.desired_state_rx.borrow().is_enabled() {
                        cancel_attempt("disabled");
                        return ConnectOutcome::Disabled;
                    }
                    self.auth_recovery = self.auth_manager.unauthorized_recovery();
                    if !self.current_enrollment.if_selected(&enrollment, || {
                        self.status_publisher.publish_connected(&enrollment);
                    }) {
                        cancel_attempt("enrollment_selection_changed");
                        continue;
                    }
                    self.transport_enrollment = Some(enrollment.clone());
                    info!(
                        websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        installation_id = %self.installation_id,
                        server_name = %self.server_name,
                        server_id = %enrollment.server_id,
                        environment_id = %enrollment.environment_id,
                        subscribe_cursor_present = subscribe_cursor.is_some(),
                        response_headers = %format_headers(response.headers()),
                        "connected to app-server remote control websocket"
                    );
                    observe_socket(socket_generation, "mobile_socket_connected", serde_json::json!({}));
                    return ConnectOutcome::Connected(Box::new(websocket_connection), socket_generation);
                }
                Err(err) => {
                    if !self.desired_state_rx.borrow().is_enabled() {
                        cancel_attempt("disabled");
                        return ConnectOutcome::Disabled;
                    }
                    if take_repaired_retry(&err, &mut repaired_retry_available) {
                        observe_socket(socket_generation, "mobile_socket_connect_failed",
                            serde_json::json!({"io_error_kind":format!("{:?}", err.kind()), "retry_delay_ms":0}));
                        continue;
                    }
                    let reconnect_delay = if let Some(deadline) = self.current_enrollment.retry_after() {
                        deadline.remaining()
                    } else if err.kind() == ErrorKind::WouldBlock {
                        self.current_enrollment
                            .snapshot()
                            .and_then(|enrollment| enrollment.next_refresh_at)
                            .map(|deadline| deadline.remaining())
                            .unwrap_or(REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL)
                    } else {
                        self.status_publisher
                            .publish_status(RemoteControlConnectionStatus::Errored);
                        let reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                        let reconnect_delay = next_reconnect_delay(&mut self.reconnect_attempt);
                        let enrollment = self.current_enrollment.snapshot();
                        warn!(
                            websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                            installation_id = %self.installation_id,
                            server_name = %self.server_name,
                            error = %err,
                            error_kind = ?err.kind(),
                            reconnect_attempt,
                            reconnect_delay = ?reconnect_delay,
                            has_enrollment = enrollment.is_some(),
                            server_id = ?enrollment.as_ref().map(|enrollment| enrollment.server_id.as_str()),
                            environment_id = ?enrollment.as_ref().map(|enrollment| enrollment.environment_id.as_str()),
                            subscribe_cursor_present = subscribe_cursor.is_some(),
                            "failed to connect to app-server remote control websocket"
                        );
                        reconnect_delay
                    };
                    observe_socket(socket_generation, "mobile_socket_connect_failed",
                        serde_json::json!({"io_error_kind":format!("{:?}", err.kind()), "retry_delay_ms":u64::try_from(reconnect_delay.as_millis()).ok()}));
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return ConnectOutcome::Shutdown,
                        changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            return ConnectOutcome::Disabled;
                        }
                        changed = self.auth_change_rx.changed() => {
                            if changed.is_err() {
                                return ConnectOutcome::Shutdown;
                            }
                            self.auth_recovery = self.auth_manager.unauthorized_recovery();
                            self.reconnect_attempt = 0;
                            info!("retrying app-server remote control websocket after auth changed");
                        }
                        () = wait_for_policy_change(&mut self.policy_rx) => {
                            info!("retrying app-server remote control websocket after managed requirements changed");
                        }
                        _ = tokio::time::sleep(reconnect_delay) => {}
                    }
                    repaired_retry_available = true;
                }
            }
        }
    }

    async fn run_connection(
        &mut self,
        websocket_connection: WebSocketConnection,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
        lifecycle: Arc<RemoteControlLifecycle>,
    ) -> ConnectionEndReason {
        if lifecycle.is_retired() {
            self.retire_transport().await;
            return ConnectionEndReason::Disabled;
        }
        if !self.transport_enrollment.as_ref().is_some_and(|enrollment| {
            self.current_enrollment.if_selected(enrollment, || {})
        }) {
            self.status_publisher.publish_connection_stopped(/*selection_changed*/ true);
            self.retire_transport().await;
            return ConnectionEndReason::SelectionChanged;
        }
        let connected_at = tokio::time::Instant::now();
        let (websocket_writer, websocket_reader) = websocket_connection.split();
        let mut join_set = tokio::task::JoinSet::new();

        join_set.spawn(Self::run_server_writer(
            self.state.clone(),
            self.server_event_rx.clone(),
            self.used_rx.clone(),
            websocket_writer,
            REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL,
            shutdown_token.clone(),
            socket_generation,
        ));
        join_set.spawn(Self::run_websocket_reader(
            self.client_tracker.clone(),
            self.state.clone(),
            websocket_reader,
            REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT,
            shutdown_token.clone(),
            socket_generation,
        ));

        let mut desired_state_rx = self.desired_state_rx.clone();
        let account_id = self
            .transport_enrollment
            .as_ref()
            .map(|enrollment| enrollment.account_id.clone());
        let auth_changed = async {
            loop {
                // Check before waiting too: an auth change may have arrived during the handshake.
                let observed_account = match load_remote_control_auth(&self.auth_manager).await {
                    Ok(auth) => Some(auth.account_id),
                    Err(_) => {
                        // Request credentials can be momentarily unusable during a
                        // same-account rotation. An established socket only needs the
                        // authoritative identity, not another usable token snapshot.
                        self.auth_manager.policy_auth_snapshot().ok()
                            .and_then(|(_, auth)| auth)
                            .filter(|auth| auth.uses_codex_backend())
                            .and_then(|auth| auth.get_account_id())
                    }
                };
                if observed_account != account_id {
                    return;
                }
                if self.auth_change_rx.changed().await.is_err() {
                    return;
                }
            }
        };
        let mut selection_changed = self.current_enrollment.selection_changed.subscribe();
        let observe_selection = async {
            loop {
                let still_selected = self.transport_enrollment.as_ref().is_some_and(|enrollment| {
                    self.current_enrollment.if_selected(enrollment, || {})
                });
                if !still_selected || selection_changed.changed().await.is_err() {
                    return;
                }
            }
        };
        let mut connection_end_reason = tokio::select! {
            _ = observe_selection => {
                self.status_publisher.publish_connection_stopped(/*selection_changed*/ true);
                ConnectionEndReason::SelectionChanged
            }
            _ = auth_changed => ConnectionEndReason::AuthChanged,
            _ = shutdown_token.cancelled() => ConnectionEndReason::Shutdown,
            _ = lifecycle.retirement_wake.cancelled() => ConnectionEndReason::Disabled,
            changed = desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                if changed.is_ok() {
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Disabled);
                    ConnectionEndReason::Disabled
                } else {
                    ConnectionEndReason::EnabledWatchClosed
                }
            }
            _ = join_set.join_next() => {
                self.status_publisher.publish_connection_stopped(/*selection_changed*/ false);
                ConnectionEndReason::ConnectionWorkerStopped
            }
        };
        shutdown_token.cancel();
        // The child token may already be cancelled by the parent. This marks
        // the connection owner's cancellation boundary, not the first signal.
        let cancel_boundary_ns = socket_generation.and_then(|_| journal_ns(std::time::Instant::now()));

        let abort_requested = Self::join_connection_workers(&mut join_set, REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT)
            .await;
        if matches!(connection_end_reason, ConnectionEndReason::ConnectionWorkerStopped)
            && self.server_event_rx.lock().await.capacity_recovery_requested
        {
            connection_end_reason = ConnectionEndReason::CapacityRollover;
        }
        if socket_generation.is_some() {
            observe_socket(socket_generation, "mobile_socket_ended", serde_json::json!({
                "reason": format!("{connection_end_reason:?}"),
                "socket_cancel_boundary_ns": cancel_boundary_ns,
                "connection_workers_joined_ns": journal_ns(std::time::Instant::now()),
                "connection_worker_join": if abort_requested { "abort_requested_then_drained" } else { "drained" },
            }));
        }
        if matches!(
            connection_end_reason,
            ConnectionEndReason::AuthChanged | ConnectionEndReason::Disabled | ConnectionEndReason::SelectionChanged
        ) {
            self.retire_transport().await;
        } else if matches!(connection_end_reason, ConnectionEndReason::CapacityRollover) {
            warn!("remote control stream identity capacity reached; rolling transport generation");
            self.retire_transport_generation(/*capacity_rollover*/ true).await;
        }
        if connected_at.elapsed() >= REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT {
            self.reconnect_attempt = 0;
        }
        connection_end_reason
    }

    async fn retire_transport(&mut self) {
        self.retire_transport_generation(/*capacity_rollover*/ false).await;
    }

    async fn retire_transport_generation(&mut self, capacity_rollover: bool) {
        // Workers have stopped. Cancel virtual clients before draining their queued output.
        self.client_tracker.lock().await.retire_clients();
        {
            let mut queued = self.server_event_rx.lock().await;
            queued.queued.clear();
            queued.encoding = [None, None];
            queued.capacity_recovery_requested = false;
            while queued.try_recv().is_ok() {}
        }
        let mut state = self.state.lock().await;
        state.outbound_buffer.buffer_by_stream.clear();
        state.outbound_buffer.used_tx.send_replace(0);
        if (capacity_rollover || state.outbound_buffer.sequence_floor > 1)
            && let Some(next) = state.next_seq_id_by_stream.values().copied().max()
        {
            state.outbound_buffer.sequence_floor = state.outbound_buffer.sequence_floor.max(next);
        }
        state.next_seq_id_by_stream.clear();
        state.last_ack_activity_by_stream.clear();
        if capacity_rollover {
            // Resubscribe to the same enrollment at its committed frontier.
            // Don't let an already admitted initialize reopen a retired route.
            state.client_segment_reassembler.replay.retire_initializes();
        } else {
            state.subscribe_cursor = None;
            state.client_segment_reassembler = ClientSegmentReassembler::default();
        }
        let decode_owner = Arc::clone(&state.inbound_decode);
        drop(state);
        decode_owner.retire().await;
        if !capacity_rollover {
            self.transport_enrollment = None;
        }
    }

    async fn join_connection_workers(
        join_set: &mut tokio::task::JoinSet<()>,
        shutdown_timeout: std::time::Duration,
    ) -> bool {
        if tokio::time::timeout(shutdown_timeout, Self::drain_join_set(join_set))
            .await
            .is_ok()
        {
            return false;
        }

        warn!(
            shutdown_timeout = ?shutdown_timeout,
            remaining_workers = join_set.len(),
            "timed out waiting for remote control connection workers to stop; aborting"
        );
        join_set.abort_all();
        Self::drain_join_set(join_set).await;
        true
    }

    async fn drain_join_set(join_set: &mut tokio::task::JoinSet<()>) {
        while join_set.join_next().await.is_some() {}
    }

    async fn run_server_writer(
        state: Arc<Mutex<WebsocketState>>,
        server_event_rx: Arc<Mutex<ServerEventReceiver>>,
        used_rx: watch::Receiver<usize>,
        websocket_writer: SplitSink<
            WebSocketConnection,
            tungstenite::Message,
        >,
        ping_interval: std::time::Duration,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) {
        let result = Self::run_server_writer_inner(
            state,
            server_event_rx,
            used_rx,
            websocket_writer,
            ping_interval,
            shutdown_token,
            socket_generation,
        )
        .await;
        if let Err(err) = result {
            observe_socket(socket_generation, "mobile_socket_writer_failed",
                serde_json::json!({"io_error_kind":format!("{:?}", err.kind()),
                    "websocket_error_class":err.get_ref().and_then(|e| e.downcast_ref::<tungstenite::Error>()).map(websocket_error_class)}));
            warn!(io_error_kind = ?err.kind(), "remote control websocket writer disconnected, err: {err}");
        } else {
            warn!("remote control websocket writer was stopped");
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
        ping_interval: std::time::Duration,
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
        let mut ping_interval =
            tokio::time::interval_at(tokio::time::Instant::now() + ping_interval, ping_interval);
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

    async fn run_websocket_reader(
        client_tracker: Arc<Mutex<ClientTracker>>,
        state: Arc<Mutex<WebsocketState>>,
        websocket_reader: SplitStream<WebSocketConnection>,
        pong_timeout: std::time::Duration,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
    ) {
        let decode_owner = Arc::clone(&state.lock().await.inbound_decode);
        let result = Self::run_websocket_reader_inner(
            client_tracker,
            state,
            websocket_reader,
            pong_timeout,
            shutdown_token,
            socket_generation,
        )
        .await;
        // Quiesce a naturally finishing parse within the shutdown grace.
        // A stalled blocking worker stays transport-owned across reconnect.
        let _ = tokio::time::timeout(INBOUND_DECODE_QUIESCE_GRACE, async {
            if let Some(job) = decode_owner.job.lock().await.as_mut() {
                job.quiesce().await;
            }
        }).await;
        if let Err(err) = result {
            observe_socket(socket_generation, "mobile_socket_reader_failed",
                serde_json::json!({"io_error_kind":format!("{:?}", err.kind()),
                    "websocket_error_class":err.get_ref().and_then(|e| e.downcast_ref::<tungstenite::Error>()).map(websocket_error_class)}));
            warn!(io_error_kind = ?err.kind(), "remote control websocket reader disconnected, err: {err}");
        } else {
            warn!("remote control websocket reader was stopped");
        }
    }

    async fn run_websocket_reader_inner(
        client_tracker: Arc<Mutex<ClientTracker>>,
        state: Arc<Mutex<WebsocketState>>,
        mut websocket_reader: impl futures::Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + Unpin,
        pong_timeout: std::time::Duration,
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
            result = ready_rx => result.map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "remote control ingress worker stopped"))?,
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
        let pong_deadline = tokio::time::sleep(pong_timeout);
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
                    return Err(io::Error::new(ErrorKind::BrokenPipe, "remote control ingress worker stopped"));
                }
                _ = &mut pong_deadline => return Err(io::Error::new(ErrorKind::TimedOut, "remote control websocket pong timeout")),
                _ = assembly_sweep.tick() => {
                    let mut state = state.lock().await;
                    if state.client_segment_reassembler.has_expired_assembly() {
                        state.client_segment_reassembler.restart_incomplete();
                        observe_socket(socket_generation, "mobile_segment_restart_required",
                            serde_json::json!({"reason":"expiredSegmentPrefix"}));
                        return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control segment assembly expired; resubscribing"));
                    }
                    continue;
                }
                result = async { (&mut pending.front_mut().expect("nonempty frontier").completion).await }, if !pending.is_empty() => {
                    if shutdown_token.is_cancelled() { return Ok(()); }
                    let delivered = result.map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "remote control ingress worker stopped"))?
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
                    InboundFrame::Envelope(completed?)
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
                                        if text.len() > super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES {
                                            return Err(io::Error::new(ErrorKind::InvalidData, "remote control text message exceeds ingress size limit"));
                                        }
                                        InboundFrame::Text(text, received)
                                    }
                                    tungstenite::Message::Pong(_) => {
                                        pong_deadline.as_mut().reset(tokio::time::Instant::now() + pong_timeout);
                                        observe_pending_decode_control(socket_generation, pending_decode_attempt, "pong");
                                        continue;
                                    }
                                    tungstenite::Message::Ping(_) => {
                                        observe_pending_decode_control(socket_generation, pending_decode_attempt, "ping");
                                        continue;
                                    }
                                    tungstenite::Message::Frame(_) => continue,
                                    tungstenite::Message::Binary(_) => {
                                        warn!("dropping unsupported binary remote-control websocket message");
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
                        let parsed = serde_json::from_str::<ClientEnvelope>(&text);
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
                        InboundFrame::Envelope(InboundEnvelope { envelope: parsed, bytes, received, completed: None, message_bytes: None })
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
                    envelope: serde_json::from_str(&text),
                    message_bytes: None,
                    bytes: text.len(),
                    received,
                    completed: None,
                },
                InboundFrame::Envelope(envelope) => envelope,
            };
            let client_envelope = match envelope {
                Ok(envelope) => envelope,
                Err(error) => {
                    if let Some(completed) = completed {
                        state.lock().await.client_segment_reassembler.commit_completed(completed.id);
                        warn!(%error, "dropping invalid reassembled remote-control message");
                        if completed.replaces_incomplete {
                            state.lock().await.client_segment_reassembler.restart_incomplete();
                            return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control replacement was not a valid initialize; resubscribing"));
                        }
                    } else {
                        warn!(%error, "failed to deserialize remote-control client event");
                    }
                    continue;
                }
            };
            if completed.is_none()
                && !client_routing_fits(&client_envelope.client_id, client_envelope.stream_id.as_ref())
            {
                warn!("dropping remote-control envelope with oversized routing identifiers");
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
                        let message = match serde_json::from_slice(&completed.raw) {
                            Ok(message) => message,
                            Err(error) => {
                                warn!(%error, "dropping invalid reassembled remote-control message");
                                state.lock().await.client_segment_reassembler.commit_completed(completed.id);
                                if completed.replaces_incomplete {
                                    state.lock().await.client_segment_reassembler.restart_incomplete();
                                    return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control replacement was not a valid initialize; resubscribing"));
                                }
                                continue;
                            }
                        };
                        completion = Some(completed);
                        ClientEnvelope { event: ClientEvent::ClientMessage { message }, ..*envelope }
                    }
                    ClientSegmentObservation::RestartRequired(envelope) => {
                        state.lock().await.client_segment_reassembler.restart_incomplete();
                        observe_socket(socket_generation, "mobile_segment_restart_required",
                            serde_json::json!({"reason":"segmentPrefixUnavailable", "seq_id":envelope.seq_id}));
                        return Err(io::Error::new(ErrorKind::ConnectionAborted, "remote control segment prefix unavailable; resubscribing"));
                    }
                    ClientSegmentObservation::Reject(envelope) => {
                        warn!(seq_id = envelope.seq_id, "retiring overloaded remote control upload");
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
                let bytes = if matches!(&envelope.event, ClientEvent::ReassemblyRejected) { wire_size_bytes } else { bytes };
                (envelope, bytes, completion)
            };
            let initialize = ingress_is_initialize(&client_envelope.event);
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
                if matches!(&client_envelope.event, ClientEvent::ClientMessage { .. } | ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected)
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
                if matches!(&client_envelope.event, ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected)
                    && let Some(stream) = client_envelope.stream_id.as_ref()
                {
                    let client = &client_envelope.client_id;
                    state.client_segment_reassembler.invalidate_stream(client, stream);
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
                        serde_json::json!({"reason":"sameStreamMessageBeforeSegmentSuffix", "seq_id":client_envelope.seq_id}));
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
            let control = bytes <= 64 * 1024 && matches!(&client_envelope.event,
                ClientEvent::ClientMessage { message } if crate::transport::ingress_message_is_control(message, message_bytes))
                || matches!(&client_envelope.event, ClientEvent::ReassemblyRejected);
            let exhausted = if control {
                control_count >= crate::transport::CONTROL_INGRESS_RESERVE
                    || bytes > (crate::transport::CONTROL_INGRESS_RESERVE * 64 * 1024).saturating_sub(control_bytes)
            } else {
                pending.len() - control_count >= super::CHANNEL_CAPACITY
                    || bytes > super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES.saturating_sub(pending_bytes - control_bytes)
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

type InboundReceipt = Option<(uuid::Uuid, u128)>;

struct InboundEnvelope {
    envelope: serde_json::Result<ClientEnvelope>,
    bytes: usize,
    received: InboundReceipt,
    completed: Option<CompletedClientSegment>,
    message_bytes: Option<usize>,
}

fn count_client_message(envelope: &ClientEnvelope) -> Option<usize> {
    match &envelope.event {
        ClientEvent::ClientMessage { message } => Some(crate::transport::count_ingress_message_bytes(message)),
        _ => None,
    }
}

enum InboundFrame {
    Text(tungstenite::Utf8Bytes, InboundReceipt),
    Envelope(InboundEnvelope),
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
            || bytes > super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES.saturating_sub(self.bytes)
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
    frame: &'static str,
) {
    if let Some(decode_attempt) = decode_attempt {
        observe_socket(socket_generation, "mobile_reassembled_decode_control", serde_json::json!({
            "frame": frame, "received_ns": codex_protocol::timing::process_monotonic_ns(),
            "pending_decode_attempt": decode_attempt,
        }));
    }
}

enum InboundDecodeInput {
    Direct(tungstenite::Utf8Bytes),
    Reassembled {
        envelope: Box<ClientEnvelope>,
        completed: CompletedClientSegment,
    },
}

#[derive(Clone)]
enum InboundDecodePayload {
    Direct(tungstenite::Utf8Bytes),
    Reassembled(Arc<Vec<u8>>),
}

impl InboundDecodePayload {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Direct(left), Self::Direct(right)) => left == right,
            (Self::Reassembled(left), Self::Reassembled(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Direct(text) => text.len(),
            Self::Reassembled(raw) => raw.len(),
        }
    }
}

enum InboundDecodedPayload {
    Direct(serde_json::Result<ClientEnvelope>),
    Reassembled(serde_json::Result<JSONRPCMessage>),
}

struct DecodedInbound {
    payload: InboundDecodedPayload,
    message_bytes: Option<usize>,
}

struct InboundDecodeOwner {
    job: Mutex<Option<InboundDecodeJob>>,
    running: Arc<Semaphore>,
}

impl Default for InboundDecodeOwner {
    fn default() -> Self {
        Self { job: Mutex::new(None), running: Arc::new(Semaphore::new(1)) }
    }
}

impl InboundDecodeOwner {
    async fn retire(&self) {
        if let Some(job) = self.job.lock().await.take() {
            // Cancel queued work; a running parse retains only its permit
            // and own input until its detached result is dropped.
            job.result.abort();
        }
    }
}

struct InboundDecodeJob {
    payload: InboundDecodePayload,
    attempt_id: uuid::Uuid,
    result: tokio::task::JoinHandle<DecodedInbound>,
    finished: Option<Result<DecodedInbound, tokio::task::JoinError>>,
}

impl InboundDecodeJob {
    async fn quiesce(&mut self) {
        if self.finished.is_none() {
            self.finished = Some((&mut self.result).await);
        }
    }
}

struct InboundDecode {
    attempt_id: Arc<std::sync::OnceLock<uuid::Uuid>>,
    result: futures::future::BoxFuture<'static, io::Result<InboundEnvelope>>,
}

impl InboundDecode {
    fn start(
        owner: Arc<InboundDecodeOwner>,
        input: InboundDecodeInput,
        received: InboundReceipt,
        socket_generation: Option<uuid::Uuid>,
    ) -> Self {
        let attempt_id = Arc::new(std::sync::OnceLock::new());
        let observed_attempt_id = Arc::clone(&attempt_id);
        let result = Box::pin(async move {
            let (payload, reassembled) = match input {
                InboundDecodeInput::Direct(text) => (InboundDecodePayload::Direct(text), None),
                InboundDecodeInput::Reassembled { envelope, completed } =>
                    (InboundDecodePayload::Reassembled(Arc::clone(&completed.raw)), Some((envelope, completed))),
            };
            let bytes = payload.len();
            let seq_id = reassembled.as_ref().and_then(|(envelope, _)| envelope.seq_id);
            let mut owned_job = owner.job.lock().await;
            if let Some(job) = owned_job.as_mut()
                && !job.payload.matches(&payload)
            {
                // A dropped connection cancels only its wait. Never submit a
                // second blocking parse while the transport still owns one.
                job.quiesce().await;
                *owned_job = None;
            }
            if owned_job.is_none() {
                let permit = Arc::clone(&owner.running).acquire_owned().await.map_err(io::Error::other)?;
                let decode_attempt = uuid::Uuid::now_v7();
                let worker_payload = payload.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let started_ns = codex_protocol::timing::process_monotonic_ns();
                    let (decoded, event, success) = match worker_payload {
                        InboundDecodePayload::Direct(text) => {
                            let result = serde_json::from_str(&text);
                            let success = result.is_ok();
                            (InboundDecodedPayload::Direct(result), "mobile_direct_decode_finished", success)
                        }
                        InboundDecodePayload::Reassembled(raw) => {
                            let result = serde_json::from_slice(&raw);
                            let success = result.is_ok();
                            (InboundDecodedPayload::Reassembled(result), "mobile_reassembled_decode_finished", success)
                        }
                    };
                    observe_socket(socket_generation, event, serde_json::json!({
                        "decode_attempt": decode_attempt, "inbound_seq_id": seq_id, "bytes": bytes,
                        "final_fragment_ns": received.map(|(_, ns)| ns), "started_ns": started_ns,
                        "finished_ns": codex_protocol::timing::process_monotonic_ns(), "decoded": success,
                    }));
                    let message_bytes = match &decoded {
                        InboundDecodedPayload::Direct(Ok(envelope))
                            if client_routing_fits(&envelope.client_id, envelope.stream_id.as_ref()) =>
                        {
                            count_client_message(envelope)
                        }
                        InboundDecodedPayload::Reassembled(Ok(message)) =>
                            Some(crate::transport::count_ingress_message_bytes(message)),
                        _ => None,
                    };
                    DecodedInbound { payload: decoded, message_bytes }
                });
                *owned_job = Some(InboundDecodeJob { payload, attempt_id: decode_attempt, result, finished: None });
            }
            let job = owned_job.as_mut().ok_or_else(|| io::Error::other("missing remote control decode owner"))?;
            let _ = observed_attempt_id.set(job.attempt_id);
            job.quiesce().await;
            let decoded = job.finished.take().ok_or_else(|| io::Error::other("missing remote control decode result"))?;
            *owned_job = None;
            let DecodedInbound { payload, message_bytes } = decoded.map_err(io::Error::other)?;
            let (envelope, completed) = match (payload, reassembled) {
                (InboundDecodedPayload::Direct(envelope), None) => (envelope, None),
                (InboundDecodedPayload::Reassembled(decoded), Some((envelope, completed))) => (
                    decoded.map(|message| ClientEnvelope { event: ClientEvent::ClientMessage { message }, ..*envelope }),
                    Some(completed),
                ),
                _ => return Err(io::Error::other("remote control decode result did not match its input")),
            };
            Ok(InboundEnvelope { envelope, bytes, received, completed, message_bytes })
        });
        Self { attempt_id, result }
    }
}

fn set_remote_control_header(
    headers: &mut tungstenite::http::HeaderMap,
    name: &'static str,
    value: &str,
) -> io::Result<()> {
    let header_value = HeaderValue::from_str(value).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid remote control header `{name}`: {err}"),
        )
    })?;
    headers.insert(name, header_value);
    Ok(())
}

fn build_remote_control_websocket_request(
    websocket_url: &str,
    enrollment: &RemoteControlEnrollment,
    installation_id: &str,
    subscribe_cursor: Option<&str>,
) -> io::Result<tungstenite::http::Request<()>> {
    let mut request = websocket_url.into_client_request().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "invalid remote control websocket URL `{}`: {}",
                diagnostic_remote_control_url(websocket_url),
                websocket_error_class(&err),
            ),
        )
    })?;
    let headers = request.headers_mut();
    headers.extend(default_headers());
    set_remote_control_header(headers, "user-agent", &remote_control_user_agent())?;
    set_remote_control_header(headers, "x-codex-server-id", &enrollment.server_id)?;
    set_remote_control_header(
        headers,
        "x-codex-name",
        &base64::engine::general_purpose::STANDARD.encode(&enrollment.server_name),
    )?;
    set_remote_control_header(
        headers,
        "x-codex-protocol-version",
        REMOTE_CONTROL_PROTOCOL_VERSION,
    )?;
    set_remote_control_header(
        headers,
        "authorization",
        &format!(
            "Bearer {}",
            enrollment
                .remote_control_token
                .as_deref()
                .ok_or_else(|| io::Error::other("missing remote control server token"))?
        ),
    )?;
    set_remote_control_header(
        headers,
        REMOTE_CONTROL_INSTALLATION_ID_HEADER,
        installation_id,
    )?;
    if let Some(subscribe_cursor) = subscribe_cursor {
        set_remote_control_header(
            headers,
            REMOTE_CONTROL_SUBSCRIBE_CURSOR_HEADER,
            subscribe_cursor,
        )?;
    }
    Ok(request)
}

fn next_reconnect_delay(reconnect_attempt: &mut u64) -> std::time::Duration {
    // The stored counter is zero-based; the backoff takes the ordinal
    // reported for this attempt, including jitter on the first retry.
    let retry_number = reconnect_attempt.saturating_add(1);
    advance_reconnect_delay(reconnect_attempt, retry_number)
}

fn advance_reconnect_delay(
    reconnect_attempt: &mut u64,
    retry_number: u64,
) -> std::time::Duration {
    let reconnect_delay = capped_backoff(
        std::time::Duration::from_millis(200),
        retry_number,
        std::time::Duration::from_secs(30),
    )
    .min(REMOTE_CONTROL_RECONNECT_BACKOFF_CAP);
    if reconnect_delay < REMOTE_CONTROL_RECONNECT_BACKOFF_CAP {
        *reconnect_attempt = (*reconnect_attempt).saturating_add(1);
    }
    reconnect_delay
}

fn reconnect_delay_after_connection_end(
    connection_end_reason: ConnectionEndReason,
    reconnect_attempt: &mut u64,
) -> Option<std::time::Duration> {
    matches!(
        connection_end_reason,
        ConnectionEndReason::ConnectionWorkerStopped
    )
    .then(|| next_reconnect_delay(reconnect_attempt))
}

/// Resolves when the managed-requirements decision changes.
async fn wait_for_policy_change(
    policy_rx: &mut watch::Receiver<RemoteControlPolicyDecision>,
) {
    if policy_rx.changed().await.is_err() {
        // The handle and its monitor own the sender for as long as this websocket runs.
        std::future::pending::<()>().await;
    }
}

pub(super) async fn connect_remote_control_websocket(
    remote_control_target: &RemoteControlTarget,
    state_db: Option<&StateRuntime>,
    mut auth_context: RemoteControlAuthContext<'_>,
    current_enrollment: &CurrentRemoteControlEnrollment,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
    socket_generation: Option<uuid::Uuid>,
) -> io::Result<(
    WebSocketConnection,
    tungstenite::http::Response<()>,
    RemoteControlEnrollment,
)> {
    // CA reads and native-root initialization may block. Keep them off the
    // connection task, before enrollment can change state or contact the server.
    let connector = {
        let mut preparation = connect_options.connector_preparation.lock().await;
        if let Some(connector) = preparation.ready.as_ref() {
            connector.clone()
        } else {
            if preparation.task.is_none() {
                let factory = connect_options.http_clients.http_client_factory().clone();
                preparation.task = Some(tokio::task::spawn_blocking(move || {
                    ensure_rustls_crypto_provider();
                    WebSocketConnector::new(&factory).map_err(io::Error::from)
                }));
            }
            let task = preparation.task.as_mut().ok_or_else(|| io::Error::other("missing TLS preparation owner"))?;
            let result = tokio::time::timeout(REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT, task).await
                .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out observing remote control websocket TLS preparation; owner retained"))?;
            preparation.task = None;
            let connector = result.map_err(io::Error::other)??;
            preparation.ready = Some(connector.clone());
            connector
        }
    };

    let (auth, enrollment) = {
        let mut current_enrollment = current_enrollment.lock().await;
        let auth = prepare_remote_control_enrollment(
            remote_control_target,
            state_db,
            &mut auth_context,
            &mut current_enrollment,
            connect_options,
            status_publisher,
        )
        .await?;
        let enrollment = current_enrollment.as_ref().cloned().ok_or_else(|| {
            io::Error::other("missing remote control enrollment after enrollment step")
        })?;
        (auth, enrollment)
    };
    let request = build_remote_control_websocket_request(
        &remote_control_target.websocket_url,
        &enrollment,
        connect_options.installation_id,
        connect_options
            .subscribe_cursor
            .filter(|(previous, _)| same_remote_control_enrollment(previous, &enrollment))
            .map(|(_, cursor)| cursor),
    )?;

    current_enrollment.admit_request()?;
    let deadline = tokio::time::Instant::now() + REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT;
    let websocket_connect_result = match tokio::time::timeout_at(
        deadline,
        connector.connect_with_deadline(
            request,
            tungstenite::protocol::WebSocketConfig::default(),
            deadline,
        ),
    )
    .await
    {
        Ok(Err(tungstenite::Error::Io(error)))
            if error.kind() == ErrorKind::TimedOut && tokio::time::Instant::now() >= deadline =>
        {
            None
        }
        Ok(result) => Some(result),
        Err(_) => None,
    }
    .ok_or_else(|| {
        io::Error::new(
            ErrorKind::TimedOut,
            format!(
                "timed out connecting to remote control websocket at `{}` after {:?}",
                diagnostic_remote_control_url(&remote_control_target.websocket_url),
                REMOTE_CONTROL_WEBSOCKET_CONNECT_TIMEOUT,
            ),
        )
    })?;

    match websocket_connect_result {
        Ok((websocket_stream, response)) => {
            Ok((websocket_stream, response.map(|_| ()), enrollment))
        }
        Err(err) => {
            observe_socket(
                socket_generation,
                "mobile_socket_handshake_failed",
                serde_json::json!({
                    "websocket_error_class": websocket_error_class(&err),
                    "http_status": match &err {
                        tungstenite::Error::Http(response) => Some(response.status().as_u16()),
                        _ => None,
                    },
                    "io_error_kind": match &err {
                        tungstenite::Error::Io(error) => Some(format!("{:?}", error.kind())),
                        _ => None,
                    },
                }),
            );
            if let tungstenite::Error::Http(response) = &err {
                let _ = current_enrollment.record_retry_after(response.status(), response.headers());
            }
            match &err {
                tungstenite::Error::Http(response)
                    if websocket_response_reports_missing_remote_app_server(response) =>
                {
                    info!(
                        "remote control websocket returned HTTP 404; replacing stale enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
                        diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        auth.account_id,
                        enrollment.server_id,
                        enrollment.environment_id
                    );
                    replace_remote_control_enrollment_if_matches(
                        state_db,
                        remote_control_target,
                        RemoteControlEnrollmentAuthContext {
                            auth: &auth,
                            recovery: &mut auth_context,
                        },
                        current_enrollment,
                        &enrollment,
                        connect_options,
                        status_publisher,
                    )
                    .await?;
                    return Err(state_repaired_error("remote control enrollment replaced; retrying with repaired state".to_string()));
                }
                tungstenite::Error::Http(response) if response.status().as_u16() == 404 => {
                    let response_body = response
                        .body()
                        .as_deref()
                        .map(describe_remote_control_error_body)
                        .unwrap_or_else(|| "<missing>".to_string());
                    warn!(
                        websocket_url = %diagnostic_remote_control_url(&remote_control_target.websocket_url),
                        account_id = %auth.account_id,
                        server_id = %enrollment.server_id,
                        environment_id = %enrollment.environment_id,
                        response_status = %response.status(),
                        response_headers = %format_headers(response.headers()),
                        response_body = %response_body,
                        "remote control websocket returned unrecognized HTTP 404; preserving enrollment before retry"
                    );
                }
                tungstenite::Error::Http(response)
                    if matches!(response.status().as_u16(), 401 | 403) =>
                {
                    clear_remote_control_server_token_if_matches(current_enrollment, &enrollment)
                        .await?;
                    return Err(io::Error::other(format!(
                        "remote control websocket auth failed with HTTP {}; refreshing server token before reconnect",
                        response.status()
                    )));
                }
                _ => {}
            }
            Err(io::Error::other(
                format_remote_control_websocket_connect_error(
                    &remote_control_target.websocket_url,
                    &err,
                ),
            ))
        }
    }
}

async fn prepare_remote_control_enrollment(
    remote_control_target: &RemoteControlTarget,
    state_db: Option<&StateRuntime>,
    auth_context: &mut RemoteControlAuthContext<'_>,
    enrollment: &mut RemoteControlEnrollmentLease<'_>,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
) -> io::Result<RemoteControlConnectionAuth> {
    let Some(state_db) = state_db else {
        **enrollment = None;
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "remote control requires sqlite state db",
        ));
    };

    let auth = match load_remote_control_auth(auth_context.auth_manager).await {
        Ok(auth) => auth,
        Err(err) => {
            if err.kind() == ErrorKind::PermissionDenied {
                // Preserve account ownership of the durable preference while logged out.
                if let Some(enrollment) = enrollment.as_mut() {
                    enrollment.clear_server_token();
                }
                status_publisher.publish_environment_id(/*environment_id*/ None);
            }
            return Err(err);
        }
    };
    if !policy_admits_current_identity(connect_options.policy, auth_context.auth_manager) {
        // The managed-requirements decision predates this account id (or denies remote
        // control). Contact no backend for the account until a decision for the current policy
        // epoch admits it; the connect loop retries when the decision changes.
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            "remote control is waiting for managed requirements for the current account",
        ));
    }
    let enrollment_account_id = enrollment.as_ref().map(|enrollment| &enrollment.account_id);
    if enrollment_account_id.is_some_and(|account_id| account_id != &auth.account_id) {
        resolve_desired_state_after_account_change(
            state_db,
            remote_control_target,
            auth_context.auth_manager,
            &auth.account_id,
            connect_options,
        )
        .await?;
        info!(
            "clearing in-memory remote control enrollment because account id changed: websocket_url={}, previous_account_id={:?}, current_account_id={:?}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            enrollment
                .as_ref()
                .map(|enrollment| enrollment.account_id.as_str()),
            auth.account_id
        );
        **enrollment = None;
        status_publisher.publish_environment_id(/*environment_id*/ None);
        if !connect_options.desired_state_tx.borrow().is_enabled() {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "remote control disabled after account changed",
            ));
        }
    }
    if let Some(enrollment) = enrollment.as_mut() {
        enrollment.remote_control_target = remote_control_target.clone();
        enrollment.server_name = connect_options.server_name.to_string();
    }

    if let Some(enrollment) = enrollment.as_ref() {
        status_publisher.publish_environment_id(Some(enrollment.environment_id.clone()));
    }

    if enrollment.is_none() {
        let loaded_enrollment = load_persisted_remote_control_enrollment(
            Some(state_db),
            remote_control_target,
            &auth.account_id,
            connect_options.app_server_client_name,
        )
        .await?;
        if let Some(loaded_enrollment) = loaded_enrollment.as_ref() {
            status_publisher.publish_environment_id(Some(loaded_enrollment.environment_id.clone()));
        }
        **enrollment = loaded_enrollment.map(|mut enrollment| {
            enrollment.server_name = connect_options.server_name.to_string();
            enrollment
        });
    }

    enroll_and_persist_remote_control_server(
        remote_control_target,
        state_db,
        RemoteControlEnrollmentAuthContext {
            auth: &auth,
            recovery: auth_context,
        },
        enrollment,
        connect_options,
        status_publisher,
        RemoteControlEnrollmentSelection::ReuseOrCreate,
    )
    .await?;

    if enrollment
        .as_ref()
        .ok_or_else(|| io::Error::other("missing remote control enrollment after enrollment step"))?
        .should_refresh_server_token()
    {
        let enrollment_ref = enrollment.as_ref().ok_or_else(|| {
            io::Error::other("missing remote control enrollment after enrollment step")
        })?;
        let server_id = enrollment_ref.server_id.clone();
        let environment_id = enrollment_ref.environment_id.clone();

        info!(
            "refreshing remote control server token: websocket_url={}, refresh_url={}, account_id={}, server_id={}, environment_id={}",
            diagnostic_remote_control_url(&remote_control_target.websocket_url),
            diagnostic_remote_control_url(&remote_control_target.refresh_url),
            auth.account_id,
            server_id,
            environment_id
        );
        let enrollment_ref = enrollment.as_mut().ok_or_else(|| {
            io::Error::other("missing remote control enrollment before server refresh")
        })?;
        let client = connect_options
            .http_clients
            .client_for_url(&remote_control_target.refresh_url)
            .await
            .map_err(io::Error::other)?;
        match refresh_remote_control_server_with_client(
            &client,
            connect_options.request_state,
            &auth,
            connect_options.installation_id,
            enrollment_ref,
        )
        .await
        {
            Ok(()) => {}
            Err(err) if is_missing_remote_app_server(&err) => {
                info!(
                    "remote control server refresh returned HTTP 404; replacing stale enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
                    diagnostic_remote_control_url(&remote_control_target.websocket_url),
                    auth.account_id,
                    server_id,
                    environment_id,
                );
                enroll_and_persist_remote_control_server(
                    remote_control_target,
                    state_db,
                    RemoteControlEnrollmentAuthContext {
                        auth: &auth,
                        recovery: auth_context,
                    },
                    enrollment,
                    connect_options,
                    status_publisher,
                    RemoteControlEnrollmentSelection::ReplaceExisting,
                )
                .await?;
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                if recover_remote_control_auth(
                    auth_context.auth_recovery,
                    auth_context.auth_change_rx,
                    &auth,
                )
                .await
                {
                    return Err(state_repaired_error(format!(
                        "{err}; retrying after auth recovery"
                    )));
                }
                enrollment_ref.clear_server_token();
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }

    let prepared = enrollment.as_ref().ok_or_else(|| {
        io::Error::other("missing remote control enrollment after credential preparation")
    })?;
    if prepared.should_refresh_server_token() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "remote control server credential expired during preparation",
        ));
    }
    Ok(auth)
}

async fn resolve_desired_state_after_account_change(
    state_db: &StateRuntime,
    remote_control_target: &RemoteControlTarget,
    auth_manager: &Arc<AuthManager>,
    account_id: &str,
    connect_options: RemoteControlConnectOptions<'_>,
) -> io::Result<()> {
    let durable_enabled = RemoteControlDesiredState::Enabled {
        persistence_preference: Some(true),
    };
    if *connect_options.desired_state_tx.borrow() != durable_enabled {
        return Ok(());
    }

    let _persistence =
        acquire_persistence_lock(connect_options.desired_state_persistence_lock).await;
    if *connect_options.desired_state_tx.borrow() != durable_enabled {
        return Ok(());
    }
    let enrollment = state_db
        .get_remote_control_enrollment(
            &remote_control_target.websocket_url,
            account_id,
            connect_options.app_server_client_name,
        )
        .await
        .map_err(io::Error::other)?;
    let current_auth = load_remote_control_auth(auth_manager).await?;
    if current_auth.account_id != account_id {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            "remote control account changed while resolving persisted preference",
        ));
    }
    let resolved_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
    connect_options.desired_state_tx.send_if_modified(|state| {
        if *state != durable_enabled || *state == resolved_state {
            return false;
        }
        *state = resolved_state;
        true
    });
    Ok(())
}

fn websocket_response_reports_missing_remote_app_server(
    response: &tungstenite::http::Response<Option<Vec<u8>>>,
) -> bool {
    response
        .body()
        .as_deref()
        .is_some_and(|body| response_reports_missing_remote_app_server(response.status(), body))
}

async fn replace_remote_control_enrollment_if_matches(
    state_db: Option<&StateRuntime>,
    remote_control_target: &RemoteControlTarget,
    auth_context: RemoteControlEnrollmentAuthContext<'_, '_>,
    current_enrollment: &CurrentRemoteControlEnrollment,
    enrollment: &RemoteControlEnrollment,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
) -> io::Result<()> {
    let Some(state_db) = state_db else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "remote control requires sqlite state db",
        ));
    };
    let mut current_enrollment = current_enrollment.lock().await;
    if !current_enrollment
        .as_ref()
        .is_some_and(|current| same_remote_control_enrollment(current, enrollment))
    {
        return Ok(());
    }
    enroll_and_persist_remote_control_server(
        remote_control_target,
        state_db,
        auth_context,
        &mut current_enrollment,
        connect_options,
        status_publisher,
        RemoteControlEnrollmentSelection::ReplaceExisting,
    )
    .await
}

async fn clear_remote_control_server_token_if_matches(
    current_enrollment: &CurrentRemoteControlEnrollment,
    enrollment: &RemoteControlEnrollment,
) -> io::Result<()> {
    let mut current_enrollment = current_enrollment.lock().await;
    let current_enrollment = current_enrollment
        .as_mut()
        .filter(|current| same_remote_control_enrollment(current, enrollment))
        .ok_or_else(|| {
            io::Error::other("missing remote control enrollment after websocket auth failure")
        })?;
    if current_enrollment.remote_control_token == enrollment.remote_control_token {
        current_enrollment.clear_server_token();
    }
    Ok(())
}

async fn enroll_and_persist_remote_control_server(
    remote_control_target: &RemoteControlTarget,
    state_db: &StateRuntime,
    auth_context: RemoteControlEnrollmentAuthContext<'_, '_>,
    enrollment: &mut RemoteControlEnrollmentLease<'_>,
    connect_options: RemoteControlConnectOptions<'_>,
    status_publisher: &RemoteControlStatusPublisher,
    selection: RemoteControlEnrollmentSelection,
) -> io::Result<()> {
    match selection {
        RemoteControlEnrollmentSelection::ReuseOrCreate => {
            if enrollment.is_some() {
                return Ok(());
            }
        }
        RemoteControlEnrollmentSelection::ReplaceExisting => {}
    }
    if !connect_options.desired_state_tx.borrow().is_enabled() {
        return Err(io::Error::new(
            ErrorKind::Interrupted,
            "remote control disabled before enrollment",
        ));
    }

    info!(
        "creating new remote control enrollment: websocket_url={}, enroll_url={}, account_id={}",
        diagnostic_remote_control_url(&remote_control_target.websocket_url),
        diagnostic_remote_control_url(&remote_control_target.enroll_url),
        auth_context.auth.account_id
    );
    let client = connect_options
        .http_clients
        .client_for_url(&remote_control_target.enroll_url)
        .await
        .map_err(io::Error::other)?;
    let new_enrollment = match enroll_remote_control_server_with_client(
        &client,
        connect_options.request_state,
        remote_control_target,
        auth_context.auth,
        connect_options.installation_id,
        connect_options.server_name,
    )
    .await
    {
        Ok(new_enrollment) => new_enrollment,
        Err(err)
            if err.kind() == ErrorKind::PermissionDenied
                && recover_remote_control_auth(
                    auth_context.recovery.auth_recovery,
                    auth_context.recovery.auth_change_rx,
                    auth_context.auth,
                )
                .await =>
        {
            return Err(state_repaired_error(format!(
                "{err}; retrying after auth recovery"
            )));
        }
        Err(err) => return Err(err),
    };
    let persistence =
        acquire_persistence_lock(connect_options.desired_state_persistence_lock).await;
    let persistence_preference = match *connect_options.desired_state_tx.borrow() {
        RemoteControlDesiredState::Enabled {
            persistence_preference,
        } => persistence_preference,
        RemoteControlDesiredState::Unknown | RemoteControlDesiredState::Disabled
        | RemoteControlDesiredState::DeferredStartup(_) => {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "remote control disabled during enrollment",
            ));
        }
    };
    let _persistence = persist_remote_control_enrollment(
        enrollment,
        state_db,
        remote_control_target,
        &auth_context.auth.account_id,
        connect_options.app_server_client_name,
        &new_enrollment,
        persistence_preference,
        persistence,
    )
    .await
    .map_err(|err| io::Error::other(format!(
        "failed to persist remote control enrollment in sqlite state db: {err}"
    )))?;
    info!(
        "created new remote control enrollment: websocket_url={}, account_id={}, server_id={}, environment_id={}",
        diagnostic_remote_control_url(&remote_control_target.websocket_url),
        new_enrollment.account_id,
        new_enrollment.server_id,
        new_enrollment.environment_id
    );
    status_publisher.publish_environment_id(Some(new_enrollment.environment_id.clone()));
    **enrollment = Some(new_enrollment);
    Ok(())
}

fn format_remote_control_websocket_connect_error(
    websocket_url: &str,
    err: &tungstenite::Error,
) -> String {
    let websocket_url = diagnostic_remote_control_url(websocket_url);
    let mut message =
        format!("failed to connect app-server remote control websocket `{websocket_url}`");
    // The raw connector error can carry a full URI; report structured details.
    let response = match err {
        tungstenite::Error::Http(response) => response,
        tungstenite::Error::Io(err) => {
            let _ = write!(message, ": I/O error {:?}", err.kind());
            if let Some(code) = err.raw_os_error() {
                let _ = write!(message, " (OS error {code})");
            }
            return message;
        }
        _ => {
            let _ = write!(message, ": {}", websocket_error_class(err));
            return message;
        }
    };
    let _ = write!(
        message,
        ": HTTP {}, {}",
        response.status(),
        format_headers(response.headers())
    );
    if let Some(body) = response.body().as_ref()
        && !body.is_empty()
    {
        let body_preview = describe_remote_control_error_body(body);
        let _ = write!(message, ", body: {body_preview}");
    }

    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outgoing_message::ConnectionId;
    use codex_app_server_protocol_types::JSONRPCRequest;
    use codex_app_server_protocol_types::RequestId;

    fn send_test_ingress(
        tx: &mpsc::Sender<ClientIngressWork>,
        key: &ClientStreamKey,
        seq: u64,
        method: &str,
    ) -> (oneshot::Receiver<Result<bool, Stopped>>, oneshot::Sender<()>) {
        let message = JSONRPCMessage::Request(JSONRPCRequest {
            id: RequestId::Integer(seq as i64),
            method: method.to_owned(),
            params: None,
            trace: None,
        });
        let cursor = format!("{}-{seq}", key.1.0);
        let (tx_complete, rx_complete) = oneshot::channel();
        let (tx_commit, rx_commit) = oneshot::channel();
        let initialize_cursor = (method == "initialize").then(|| Arc::from(cursor.as_str()));
        tx.try_send((
            ClientEnvelope {
                client_id: key.0.clone(),
                stream_id: Some(key.1.clone()),
                seq_id: Some(seq),
                cursor: Some(cursor),
                event: ClientEvent::ClientMessage { message },
            },
            initialize_cursor,
            Some(128),
            tx_complete,
            rx_commit,
        )).unwrap();
        (rx_complete, tx_commit)
    }

    fn read_initialized_connection(
        events: &mut mpsc::Receiver<TransportEvent>,
    ) -> (ConnectionId, CancellationToken) {
        let TransportEvent::ConnectionOpened {
            connection_id, disconnect_sender: Some(disconnect), ..
        } = events.try_recv().unwrap() else {
            panic!("expected connection open");
        };
        assert!(matches!(
            events.try_recv().unwrap(),
            TransportEvent::IncomingMessage { connection_id: id, .. } if id == connection_id
        ));
        (connection_id, disconnect)
    }

    type LoopbackSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn connect_loopback_reader(
        tracker: &Arc<Mutex<ClientTracker>>,
        state: &Arc<Mutex<WebsocketState>>,
        shutdown: &CancellationToken,
        expected_cursor: Option<&str>,
    ) -> (LoopbackSocket, AbortOnDropHandle<io::Result<()>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let target = super::super::protocol::normalize_remote_control_url(&format!(
            "http://{address}"
        )).unwrap();
        let enrollment = RemoteControlEnrollment {
            remote_control_target: target.clone(),
            account_id: "local-account".into(),
            environment_id: "local-environment".into(),
            server_id: "local-server".into(),
            server_name: "local-server".into(),
            remote_control_token: Some("loopback-only".into()),
            expires_at: None,
            next_refresh_at: None,
        };
        let cursor = state.lock().await.subscribe_cursor.clone();
        let request = build_remote_control_websocket_request(
            &target.websocket_url, &enrollment, "local-installation", cursor.as_deref(),
        ).unwrap();
        let (client, relay) = tokio::join!(
            async {
                let stream = tokio::net::TcpStream::connect(address).await.unwrap();
                tokio_tungstenite::client_async(request, stream).await.unwrap().0
            },
            async {
                let (stream, _) = listener.accept().await.unwrap();
                tokio_tungstenite::accept_hdr_async(stream, |request: &tungstenite::handshake::server::Request, response| {
                    let received = request.headers().get(REMOTE_CONTROL_SUBSCRIBE_CURSOR_HEADER)
                        .map(|header| header.to_str().unwrap());
                    assert_eq!(received, expected_cursor);
                    Ok(response)
                }).await.unwrap()
            },
        );
        let reader = AbortOnDropHandle::new(tokio::spawn(
            RemoteControlWebsocket::run_websocket_reader_inner(
                tracker.clone(), state.clone(), client,
                REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT, shutdown.clone(), None,
            ),
        ));
        (relay, reader)
    }

    async fn send_wire_event(
        relay: &mut LoopbackSocket,
        key: &ClientStreamKey,
        seq_id: u64,
        cursor: &str,
        event: ClientEvent,
    ) {
        let envelope = ClientEnvelope {
            client_id: key.0.clone(),
            stream_id: Some(key.1.clone()),
            seq_id: Some(seq_id),
            cursor: Some(cursor.to_owned()),
            event,
        };
        relay.send(tungstenite::Message::Text(serde_json::to_string(&envelope).unwrap().into()))
            .await.unwrap();
    }

    async fn fence_wire_reader(relay: &mut LoopbackSocket) {
        let ping = tungstenite::Message::Ping(vec![7].into());
        relay.send(ping).await.unwrap();
        assert_eq!(
            relay.next().await.unwrap().unwrap(),
            tungstenite::Message::Pong(vec![7].into()),
        );
    }

    #[tokio::test]
    async fn loopback_reconnect_preserves_segment_prefix_and_virtual_route() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (outbound_buffer, _) = BoundedOutboundBuffer::new();
            let shutdown = CancellationToken::new();
            let (server_event_tx, _server_event_rx) = mpsc::channel(8);
            let (server_status_tx, _server_status_rx) = mpsc::channel(8);
            let (transport_tx, mut events) = ControlReserveSender::channel(8);
            let tracker = Arc::new(Mutex::new(ClientTracker::new(
                server_event_tx, server_status_tx, transport_tx,
                outbound_buffer.retired_tx.clone(), &shutdown,
            )));
            let state = Arc::new(Mutex::new(WebsocketState {
                outbound_buffer,
                subscribe_cursor: None,
                next_seq_id_by_stream: HashMap::new(),
                last_ack_activity_by_stream: HashMap::new(),
                client_segment_reassembler: ClientSegmentReassembler::default(),
                inbound_decode: Arc::default(),
                encoding_admission: std::array::from_fn(|_| Arc::new(Semaphore::new(1))),
            }));
            let key = (ClientId("phone".to_owned()), StreamId("stream".to_owned()));
            let initialize = JSONRPCMessage::Request(JSONRPCRequest {
                id: RequestId::Integer(1),
                method: "initialize".to_owned(),
                params: None,
                trace: None,
            });
            let request = JSONRPCMessage::Request(JSONRPCRequest {
                id: RequestId::Integer(2),
                method: "thread/list".to_owned(),
                params: Some(serde_json::json!({"test_payload": "x".repeat(INBOUND_DECODE_OFFLOAD_BYTES)})),
                trace: None,
            });
            let serialized = serde_json::to_vec(&request).unwrap();
            let (prefix, suffix) = serialized.split_at(serialized.len() / 2);
            let segment = |id, data: &[u8]| ClientEvent::ClientMessageChunk {
                segment_id: id,
                segment_count: 2,
                message_size_bytes: serialized.len(),
                message_chunk_base64: base64::engine::general_purpose::STANDARD.encode(data),
            };
            let (mut relay, reader) = connect_loopback_reader(&tracker, &state, &shutdown.child_token(), None).await;
            send_wire_event(&mut relay, &key, 1, "baseline", ClientEvent::ClientMessage {
                message: initialize.clone(),
            }).await;
            let Some(TransportEvent::ConnectionOpened { connection_id, disconnect_sender: Some(disconnect), .. }) =
                events.recv().await else { panic!("expected a virtual connection open") };
            assert!(matches!(events.recv().await,
                Some(TransportEvent::IncomingMessage { connection_id: id, message, .. })
                    if id == connection_id && message == initialize));
            while state.lock().await.subscribe_cursor.as_deref() != Some("baseline") {
                tokio::task::yield_now().await;
            }

            send_wire_event(&mut relay, &key, 2, "prefix", segment(0, prefix)).await;
            send_wire_event(&mut relay, &key, 99, "later-ack", ClientEvent::Ack { segment_id: None }).await;
            fence_wire_reader(&mut relay).await;
            assert_eq!(state.lock().await.subscribe_cursor.as_deref(), Some("baseline"));
            assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
            // TCP EOF without a WebSocket Close is one source of the broad
            // InvalidData/protocol observation. Do not assume it is the only one.
            drop(relay);
            let error = reader.await.unwrap().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(matches!(
                error.get_ref().and_then(|source| source.downcast_ref::<tungstenite::Error>()),
                Some(tungstenite::Error::Protocol(
                    tungstenite::error::ProtocolError::ResetWithoutClosingHandshake
                ))
            ));

            let second_socket = shutdown.child_token();
            let (mut relay, reader) = connect_loopback_reader(&tracker, &state, &second_socket, Some("baseline")).await;
            send_wire_event(&mut relay, &key, 2, "suffix", segment(1, suffix)).await;
            assert!(matches!(events.recv().await,
                Some(TransportEvent::IncomingMessage { connection_id: id, message, .. })
                    if id == connection_id && message == request));
            assert!(!disconnect.is_cancelled());
            // Replaying a complete operation is not a second app-server admission.
            send_wire_event(&mut relay, &key, 2, "duplicate-prefix", segment(0, prefix)).await;
            send_wire_event(&mut relay, &key, 2, "duplicate-suffix", segment(1, suffix)).await;
            while state.lock().await.subscribe_cursor.as_deref() != Some("duplicate-suffix") {
                tokio::task::yield_now().await;
            }
            assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
            second_socket.cancel();
            reader.await.unwrap().unwrap();
            shutdown.cancel();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn outbound_retirement_survives_socket_loss_before_cursor_commit() {
        check_outbound_retirement_on_reconnect(true).await;
    }

    #[tokio::test]
    async fn outbound_retirement_fences_reconnect_even_before_join_is_observed() {
        check_outbound_retirement_on_reconnect(false).await;
    }

    async fn check_outbound_retirement_on_reconnect(join_observed: bool) {
        let (outbound_buffer, _) = BoundedOutboundBuffer::new();
        let mut retired = outbound_buffer.retired_tx.subscribe();
        let (server_event_tx, _server_event_rx) = mpsc::channel(8);
        let (server_status_tx, _server_status_rx) = mpsc::channel(8);
        let (transport_tx, mut events) = ControlReserveSender::channel(8);
        let full_transport = CancellationToken::new();
        let tracker = Arc::new(Mutex::new(ClientTracker::new(
            server_event_tx, server_status_tx, transport_tx,
            outbound_buffer.retired_tx.clone(), &full_transport,
        )));
        let state = Arc::new(Mutex::new(WebsocketState {
            outbound_buffer,
            subscribe_cursor: Some("before-stopped-route".to_owned()),
            next_seq_id_by_stream: HashMap::new(),
            last_ack_activity_by_stream: HashMap::new(),
            client_segment_reassembler: ClientSegmentReassembler::default(),
            inbound_decode: Arc::default(),
            encoding_admission: std::array::from_fn(|_| Arc::new(Semaphore::new(1))),
        }));
        let client = ClientId("phone".to_owned());
        let stopped = (client.clone(), StreamId("retired".to_owned()));
        let sibling = (client, StreamId("sibling".to_owned()));
        {
            let mut state = state.lock().await;
            for (client_id, stream_id) in [&stopped, &sibling] {
                assert!(matches!(
                    state.client_segment_reassembler.observe(ClientEnvelope {
                        client_id: client_id.clone(),
                        stream_id: Some(stream_id.clone()),
                        seq_id: Some(2),
                        cursor: Some("uncommitted-segment".to_owned()),
                        event: ClientEvent::ClientMessageChunk {
                            segment_id: 0,
                            segment_count: 2,
                            message_size_bytes: 2,
                            message_chunk_base64: "YQ==".to_owned(),
                        },
                    }),
                    ClientSegmentObservation::Pending
                ));
            }
        }
        let first_socket = full_transport.child_token();
        let (first_tx, first_rx) = mpsc::channel(8);
        let (first_ready, mut first_ready_rx) = oneshot::channel();
        let mut first = Box::pin(run_client_ingress(
            tracker.clone(), state.clone(), first_rx, first_ready, first_socket.clone(),
        ));
        let (mut sibling_ready, sibling_commit) = send_test_ingress(&first_tx, &sibling, 1, "initialize");
        assert!(futures::poll!(&mut first).is_pending());
        assert!(matches!(sibling_ready.try_recv(), Ok(Ok(true))));
        first_ready_rx.try_recv().unwrap();
        let (sibling_id, sibling_token) = read_initialized_connection(&mut events);
        sibling_commit.send(()).unwrap();

        // App-server admitted this initialize, but the reader hasn't committed the
        // cursor. The app-server signals that only this route lost its writer.
        let (mut stopped_ready, stopped_commit) = send_test_ingress(&first_tx, &stopped, 1, "initialize");
        assert!(futures::poll!(&mut first).is_pending());
        assert!(matches!(stopped_ready.try_recv(), Ok(Ok(true))));
        let (old_id, disconnect) = read_initialized_connection(&mut events);
        if join_observed {
            disconnect.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(2), retired.changed())
                .await.unwrap().unwrap();
            // The previous owner observes the exit but is still waiting for
            // the reader to publish its pending receive frontier.
            assert!(futures::poll!(&mut first).is_pending());
            assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
        first_socket.cancel();
        drop(first);
        drop(stopped_commit);
        if !join_observed {
            // No ingress task owns the JoinSet while the physical socket is down.
            disconnect.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(2), retired.changed())
                .await.unwrap().unwrap();
            assert!(tracker.lock().await.stopped_writers().is_empty());
        }
        assert_eq!(state.lock().await.subscribe_cursor.as_deref(), Some("before-stopped-route"));

        let next_socket = full_transport.child_token();
        let (next_tx, next_rx) = mpsc::channel(8);
        let (next_ready, mut next_ready_rx) = oneshot::channel();
        let mut next = Box::pin(run_client_ingress(
            tracker.clone(), state.clone(), next_rx, next_ready, next_socket.clone(),
        ));
        {
            let _state_lock = state.lock().await;
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            assert!(std::future::Future::poll(next.as_mut(), &mut cx).is_pending());
            assert!(matches!(
                next_ready_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
        assert!(futures::poll!(&mut next).is_pending());
        next_ready_rx.try_recv().unwrap();
        {
            let state = state.lock().await;
            assert!(!state.client_segment_reassembler.stream_has_incomplete(&stopped.0, Some(&stopped.1)));
            assert!(state.client_segment_reassembler.stream_has_incomplete(&sibling.0, Some(&sibling.1)));
            assert_eq!(state.subscribe_cursor.as_deref(), Some("before-stopped-route"));
        }
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await,
            Ok(Some(TransportEvent::ConnectionClosed { connection_id })) if connection_id == old_id
        ));

        // A sibling retains exactly the same live generation across reconnect.
        let (mut ready, committed) = send_test_ingress(&next_tx, &sibling, 2, "thread/list");
        assert!(futures::poll!(&mut next).is_pending());
        assert!(matches!(ready.try_recv(), Ok(Ok(true))));
        committed.send(()).unwrap();
        assert!(!sibling_token.is_cancelled());
        assert!(matches!(events.try_recv().unwrap(), TransportEvent::IncomingMessage {
            connection_id, ..
        } if connection_id == sibling_id));

        // Replay may reinitialize the stopped route, but not on its dead writer.
        let (mut ready, committed) = send_test_ingress(&next_tx, &stopped, 1, "initialize");
        assert!(futures::poll!(&mut next).is_pending());
        assert!(matches!(ready.try_recv(), Ok(Ok(true))));
        committed.send(()).unwrap();
        let (new_id, new_token) = read_initialized_connection(&mut events);
        assert_ne!(new_id, old_id);
        assert!(!new_token.is_cancelled());
        assert!(matches!(events.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        next_socket.cancel();
        assert!(futures::poll!(&mut next).is_ready());
    }
}
