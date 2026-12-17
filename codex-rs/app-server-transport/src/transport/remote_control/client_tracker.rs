use super::CHANNEL_CAPACITY;
use super::TransportEvent;
use super::next_connection_id;
use super::protocol::ClientEnvelope;
pub use super::protocol::ClientEvent;
pub use super::protocol::ClientId;
use super::protocol::PongStatus;
use super::protocol::ServerEvent;
use super::protocol::StreamId;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::ConnectionOrigin;
use crate::transport::ControlReserveSender;
use crate::transport::remote_control::QueuedServerEnvelope;
use codex_app_server_protocol_types::JSONRPCMessage;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::Id;
use tokio::task::JoinSet;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

const MAX_REMOTE_CONTROL_CLIENTS: usize = 4096;
const REMOTE_CONTROL_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(crate) const REMOTE_CONTROL_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const REMOTE_CONTROL_TRANSPORT_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const UNKNOWN_PONG_REPLAY_TTL: Duration = Duration::from_secs(30);
/// Most unacknowledged data envelopes one stream may have in flight. With one,
/// every message waited a relay round trip for the previous ACK and a busy
/// session outran its phone. The window starts at one and widens by one per
/// acknowledged envelope, so a stream that never acknowledges still holds a
/// single shared replay slot.
const REMOTE_CONTROL_STREAM_REPLAY_WINDOW: usize = 8;

#[derive(Debug)]
pub(crate) struct Stopped;

struct ClientState {
    connection_id: ConnectionId,
    writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_token: CancellationToken,
    last_activity_at: Instant,
    last_inbound_seq_id: Option<u64>,
    // Keep accepted identities across same-stream replacement until retirement.
    // Count and serialized bytes share the existing ingress/message budgets.
    admitted_initializes: Vec<AdmittedInitialize>,
    status_tx: watch::Sender<PongStatus>,
}

enum InitializeIdentity {
    RelayCursor(Arc<str>),
    NoCursor(u64, JSONRPCMessage),
}

struct AdmittedInitialize {
    identity: InitializeIdentity,
    bytes: usize,
}

#[derive(Clone)]
struct OutboundLane {
    sender: mpsc::Sender<QueuedServerEnvelope>,
    slots: Arc<tokio::sync::Semaphore>,
    bytes: Arc<tokio::sync::Semaphore>,
}

impl OutboundLane {
    fn new(sender: mpsc::Sender<QueuedServerEnvelope>, bytes: usize) -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(sender.max_capacity())),
            bytes: Arc::new(tokio::sync::Semaphore::new(bytes)),
            sender,
        }
    }

    async fn acquire_credit(
        &self, stream: tokio::sync::OwnedSemaphorePermit, cost: u32,
    ) -> Option<Arc<super::ReplayCredit>> {
        let bytes = Arc::clone(&self.bytes).acquire_many_owned(cost).await.ok()?;
        let global = Arc::clone(&self.slots).acquire_owned().await.ok()?;
        Some(Arc::new(super::ReplayCredit {
            _stream: Some(stream),
            _global: global,
            _bytes: bytes,
            attempted_frames: std::sync::atomic::AtomicUsize::new(0),
        }))
    }
}

pub(super) type ClientStreamKey = (ClientId, StreamId);

pub(super) enum IngressTrackerEvent {
    WriterStopped,
    Closed(ClientStreamKey),
}

pub(super) enum IngressEffect {
    Ready,
    Closing(ClientStreamKey),
    Opening(Box<PendingClientOpen>),
}

#[derive(Default)]
pub(super) struct OpeningReservations {
    pub(super) streams: usize,
    pub(super) identities: usize,
    pub(super) bytes: usize,
}

pub(super) struct PendingClientOpen {
    pub(super) key: ClientStreamKey,
    pub(super) reservations: OpeningReservations,
    event_sender: ControlReserveSender<TransportEvent>,
    client: ClientState,
    writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    status_rx: watch::Receiver<PongStatus>,
    is_legacy: bool,
    seq_id: Option<u64>,
    admitted_initialize: Option<AdmittedInitialize>,
    message: JSONRPCMessage,
    message_bytes: usize,
}

impl PendingClientOpen {
    // Polled directly by the ingress owner: if this send becomes ready,
    // the same task poll installs the route before its next suspension.
    pub(super) async fn send_open(&self) -> Result<(), Stopped> {
        let event = TransportEvent::ConnectionOpened {
            connection_id: self.client.connection_id,
            origin: ConnectionOrigin::RemoteControl,
            writer: self.client.writer.clone(),
            disconnect_sender: Some(self.client.disconnect_token.clone()),
        };
        match timeout(
            REMOTE_CONTROL_TRANSPORT_EVENT_SEND_TIMEOUT,
            self.event_sender.send_unreserved(event),
        ).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                warn!(transport_event = "connection_opened", "remote control transport event receiver dropped");
                Err(Stopped)
            }
            Err(_) => {
                warn!(transport_event = "connection_opened", timeout = ?REMOTE_CONTROL_TRANSPORT_EVENT_SEND_TIMEOUT,
                    "timed out forwarding remote control transport event");
                Err(Stopped)
            }
        }
    }
}

// Only forwarded client messages count. Socket pings, outbound broadcasts
// and relay acknowledgements do not establish device activity.
#[derive(Default)]
pub(super) struct ClientActivity {
    seen: std::sync::Mutex<HashMap<String, i64>>,
}

impl ClientActivity {
    fn record(&self, client: &ClientId) {
        // Bound both dimensions independently of the relay's frame size.
        if client.0.is_empty() || client.0.len() > 256 {
            return;
        }
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let mut seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last) = seen.get_mut(&client.0) {
            *last = (*last).max(now);
            return;
        }
        if seen.len() >= MAX_REMOTE_CONTROL_CLIENTS
            && let Some(oldest) = seen.iter().min_by_key(|(_, at)| **at).map(|(id, _)| id.clone())
        {
            seen.remove(&oldest);
        }
        seen.insert(client.0.clone(), now);
    }

    pub(super) fn merge(&self, clients: &mut [codex_app_server_protocol_types::RemoteControlClient]) {
        let seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for client in clients {
            client.last_seen_at = client.last_seen_at.max(seen.get(&client.client_id).copied());
        }
    }
}

pub(crate) struct ClientTracker {
    pub(super) activity: Arc<ClientActivity>,
    clients: HashMap<(ClientId, StreamId), ClientState>,
    legacy_stream_ids: HashMap<ClientId, StreamId>,
    // The (client, stream) pair is still the replay key. A legacy unknown
    // heartbeat must not allocate another sequence identity for the same client.
    unknown_legacy_stream_id: StreamId,
    join_set: JoinSet<(ClientId, StreamId, ConnectionId)>,
    // A physical socket can end after joining a writer but before committing
    // earlier ingress on its route. Retain that retirement with the clients.
    stopped_writers: HashSet<ClientStreamKey>,
    cleanup: JoinSet<Result<(), Stopped>>,
    closing: HashMap<Id, ClientStreamKey>,
    data_lane: OutboundLane,
    status_lane: OutboundLane,
    unknown_replay: Arc<tokio::sync::Semaphore>,
    unknown_expiry: Option<tokio_util::task::AbortOnDropHandle<()>>,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    replay_retired_tx: watch::Sender<()>,
    // Unlike the child below, this is not cancelled by tracker-only shutdown.
    transport_shutdown_token: CancellationToken,
    shutdown_token: CancellationToken,
}

impl ClientTracker {
    pub(crate) fn new(
        server_event_tx: mpsc::Sender<QueuedServerEnvelope>,
        server_status_tx: mpsc::Sender<QueuedServerEnvelope>,
        transport_event_tx: ControlReserveSender<TransportEvent>,
        replay_retired_tx: watch::Sender<()>,
        shutdown_token: &CancellationToken,
    ) -> Self {
        Self {
            activity: Arc::default(),
            clients: HashMap::new(),
            legacy_stream_ids: HashMap::new(),
            unknown_legacy_stream_id: StreamId::new_random(),
            join_set: JoinSet::new(),
            stopped_writers: HashSet::new(),
            cleanup: JoinSet::new(),
            closing: HashMap::new(),
            data_lane: OutboundLane::new(server_event_tx, super::REPLAY_BYTE_BUDGET),
            status_lane: OutboundLane::new(server_status_tx, super::STATUS_REPLAY_BYTE_BUDGET),
            unknown_replay: Arc::new(tokio::sync::Semaphore::new(1)),
            unknown_expiry: None,
            transport_event_tx,
            replay_retired_tx,
            transport_shutdown_token: shutdown_token.clone(),
            shutdown_token: shutdown_token.child_token(),
        }
    }

    pub(super) async fn bookkeep_ingress(&mut self) -> Result<IngressTrackerEvent, Stopped> {
        loop {
            tokio::select! {
                joined = self.join_set.join_next(), if !self.join_set.is_empty() => {
                    if let Some(Ok((client_id, stream_id, connection_id))) = joined {
                        let key = (client_id, stream_id);
                        // Old writers may exit after same-stream replacement.
                        if self.clients.get(&key).is_some_and(|client| client.connection_id == connection_id) {
                            self.stopped_writers.insert(key);
                            return Ok(IngressTrackerEvent::WriterStopped);
                        }
                    }
                }
                closed = self.cleanup.join_next_with_id(), if !self.cleanup.is_empty() => {
                    let (id, result) = closed.ok_or(Stopped)?.map_err(|error| {
                        self.closing.remove(&error.id());
                        Stopped
                    })?;
                    let key = self.closing.remove(&id).ok_or(Stopped)?;
                    result?;
                    return Ok(IngressTrackerEvent::Closed(key));
                }
                else => return futures::future::pending().await,
            }
        }
    }

    pub(super) fn record_already_stopped_writers(&mut self) {
        // A route can lose its writer between sockets, before any ingress
        // owner has polled its JoinSet. Fence that route before reading replay.
        self.stopped_writers.extend(
            self.clients
                .iter()
                .filter(|(_, client)| {
                    client.disconnect_token.is_cancelled() || client.writer.is_closed()
                })
                .map(|(key, _)| key.clone()),
        );
    }

    pub(super) fn stopped_writers(&self) -> &HashSet<ClientStreamKey> {
        &self.stopped_writers
    }

    pub(crate) async fn shutdown(&mut self) {
        self.shutdown_token.cancel();
        self.close_all_clients().await;
    }

    pub(super) async fn close_all_clients(&mut self) {
        self.retire_clients();
        self.drain_join_set().await;
        // Final shutdown must reap every cleanup, even if one fails.
        let mut reported_failure = false;
        while let Some((_, result)) = self.join_next_cleanup().await {
            if reported_failure {
                continue;
            }
            match result {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => {
                    warn!(?error, "remote control client cleanup failed during shutdown");
                }
                Err(error) => {
                    warn!(%error, "remote control client cleanup task failed during shutdown");
                }
            }
            reported_failure = true;
        }
    }

    // Detach and cancel the entire old set before any reliable delivery can wait.
    // Cleanup tasks remain owned by the tracker across connection-worker aborts.
    pub(super) fn retire_clients(&mut self) {
        let clients = std::mem::take(&mut self.clients);
        self.stopped_writers.clear();
        self.legacy_stream_ids.clear();
        self.unknown_legacy_stream_id = StreamId::new_random();
        for (key, client) in clients {
            observe_retirement(client.connection_id, "transport_retired");
            client.disconnect_token.cancel();
            self.spawn_connection_closed(key, client.connection_id);
        }
        self.replay_retired_tx.send_replace(());
    }

    // A streamless legacy operation may alias the assigned ID. Explicit
    // streams of the same client otherwise do not wait for one another.
    pub(super) fn can_start_initialize(&self) -> bool {
        // If closes remain backpressured, existing routes can still retire,
        // but stop recycling capacity into new routes. The closing set stays
        // bounded by this threshold plus the live/opening client cap.
        self.closing.len() < MAX_REMOTE_CONTROL_CLIENTS
    }

    pub(super) fn cleanup_pending(&self, client: &ClientId, stream: Option<&StreamId>) -> bool {
        self.closing.values().any(|(closing_client, closing_stream)| {
            closing_client == client && stream.is_none_or(|stream| stream == closing_stream)
        })
    }

    async fn join_next_cleanup(
        &mut self,
    ) -> Option<(Option<ClientStreamKey>, Result<Result<(), Stopped>, tokio::task::JoinError>)> {
        let result = self.cleanup.join_next_with_id().await?;
        let id = match &result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        Some((self.closing.remove(&id), result.map(|(_, result)| result)))
    }

    pub(super) fn contains_client_stream(
        &self,
        client_id: &ClientId,
        stream_id: Option<&StreamId>,
    ) -> bool {
        let Some(stream_id) = stream_id.or_else(|| self.legacy_stream_id(client_id)) else {
            return false;
        };
        self.clients
            .contains_key(&(client_id.clone(), stream_id.clone()))
    }

    pub(super) fn legacy_stream_id(&self, client_id: &ClientId) -> Option<&StreamId> {
        self.legacy_stream_ids.get(client_id)
    }

    async fn drain_join_set(&mut self) {
        while self.join_set.join_next().await.is_some() {}
    }

    pub(super) fn handle_message(
        &mut self,
        client_envelope: ClientEnvelope,
        initialize_cursor: Option<Arc<str>>,
        message_bytes: Option<usize>,
        reservations: &OpeningReservations,
    ) -> Result<IngressEffect, Stopped> {
        let ClientEnvelope {
            client_id,
            event,
            stream_id,
            seq_id,
            cursor: _,
        } = client_envelope;
        let is_legacy_stream_id = stream_id.is_none();
        let is_initialize = matches!(&event, ClientEvent::ClientMessage { message } if remote_control_message_starts_connection(message));
        let unknown_legacy_ping = is_legacy_stream_id
            && matches!(&event, ClientEvent::Ping)
            && self.legacy_stream_id(&client_id).is_none();
        let stream_id = match stream_id {
            Some(stream_id) => stream_id,
            None if is_initialize => {
                // TODO(ruslan): delete this fallback once all clients are updated to send stream_id.
                self.legacy_stream_id(&client_id)
                    .cloned()
                    .unwrap_or_else(StreamId::new_random)
            }
            None => self
                .legacy_stream_id(&client_id)
                .cloned()
                .unwrap_or_else(|| {
                    if unknown_legacy_ping {
                        self.unknown_legacy_stream_id.clone()
                    } else {
                        StreamId(String::new())
                    }
                }),
        };
        if stream_id.0.is_empty() {
            return Ok(IngressEffect::Ready);
        }
        let client_key = (client_id.clone(), stream_id.clone());
        match event {
            ClientEvent::ClientMessage { message } => {
                let message_bytes = message_bytes.ok_or(Stopped)?;
                // Only an exact admitted replay is redundant. A new initialize,
                // even with a reset sequence, still replaces the old generation.
                let admitted_initialize = if is_initialize && (initialize_cursor.is_some() || seq_id.is_some()) {
                    let prior = self.clients.get(&client_key)
                        .map(|client| client.admitted_initializes.as_slice()).unwrap_or_default();
                    if prior.iter().any(|admitted| match (&admitted.identity, &initialize_cursor) {
                        (InitializeIdentity::RelayCursor(previous), Some(cursor)) => previous == cursor,
                        (InitializeIdentity::NoCursor(previous_seq, previous), None) =>
                            Some(*previous_seq) == seq_id && previous == &message,
                        _ => false,
                    }) {
                        return Ok(IngressEffect::Ready);
                    }
                    let bytes = match &initialize_cursor {
                        Some(cursor) => cursor.len(),
                        None => message_bytes,
                    };
                    let retained_bytes = self.clients.values().flat_map(|client| &client.admitted_initializes)
                        .map(|admitted| admitted.bytes).sum::<usize>() + reservations.bytes;
                    let retained_identities = self.clients.values().map(|client| client.admitted_initializes.len())
                        .sum::<usize>() + reservations.identities;
                    if prior.len() >= CHANNEL_CAPACITY || retained_identities >= 4096
                        || bytes > super::segment::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES
                            .saturating_sub(retained_bytes)
                    {
                        // Reject the initialize without evicting admitted
                        // identities or reconnecting unrelated streams. The
                        // reader still commits the envelope in receive order.
                        warn!("remote control initialize replay identity capacity reached; rejecting initialize");
                        if let Some(client) = self.clients.get(&client_key)
                            && let JSONRPCMessage::Request(request) = message
                        {
                            // The RPC owner validates the request ID. With no
                            // live route, no application reply is possible.
                            if crate::transport::enqueue_request_rejection(
                                &self.transport_event_tx,
                                client.connection_id,
                                request.id,
                                codex_app_server_protocol_types::JSONRPCErrorError {
                                    code: -32603,
                                    message: "Remote initialize history is full; use a new stream".to_string(),
                                    data: None,
                                },
                            ).is_ok() {
                                return Ok(IngressEffect::Ready);
                            }
                        }
                        // Never commit a silent rejection on a still-live route.
                        let closed = self.close_client(&client_key, "initialize_rejection_failed");
                        self.send_unknown(client_id, stream_id);
                        return Ok(if closed { IngressEffect::Closing(client_key) } else { IngressEffect::Ready });
                    }
                    let identity = match (initialize_cursor, seq_id) {
                        (Some(cursor), _) => InitializeIdentity::RelayCursor(cursor),
                        (None, Some(seq_id)) => InitializeIdentity::NoCursor(seq_id, message.clone()),
                        (None, None) => return Err(Stopped),
                    };
                    Some(AdmittedInitialize { identity, bytes })
                } else {
                    None
                };
                if let Some(seq_id) = seq_id
                    && let Some(client) = self.clients.get(&client_key)
                    && client
                        .last_inbound_seq_id
                        .is_some_and(|last_seq_id| last_seq_id >= seq_id)
                    && !is_initialize
                {
                    return Ok(IngressEffect::Ready);
                }

                let mut admitted_initializes = Vec::new();
                if is_initialize && let Some(client) = self.clients.get_mut(&client_key) {
                    admitted_initializes = std::mem::take(&mut client.admitted_initializes);
                    self.close_client(&client_key, "reinitialized");
                }

                if let Some((connection_id, writer)) = self.clients.get_mut(&client_key).map(|client| {
                    client.last_activity_at = Instant::now();
                    (client.connection_id, client.writer.clone())
                }) {
                    self.forward_message(&writer, connection_id, message, message_bytes)?;
                    self.record_inbound_message_delivery(&client_key, seq_id);
                    return Ok(IngressEffect::Ready);
                }

                if !is_initialize {
                    return Ok(IngressEffect::Ready);
                }

                if self.clients.len() + reservations.streams >= MAX_REMOTE_CONTROL_CLIENTS {
                    warn!("remote control active client capacity reached");
                    return Err(Stopped);
                }
                let connection_id = next_connection_id();
                let (writer_tx, writer_rx) =
                    mpsc::channel::<QueuedOutgoingMessage>(CHANNEL_CAPACITY);
                let disconnect_token = self.shutdown_token.child_token();
                let reservations = OpeningReservations {
                    streams: 1,
                    identities: admitted_initializes.len() + usize::from(admitted_initialize.is_some()),
                    bytes: admitted_initializes.iter().map(|admitted| admitted.bytes).sum::<usize>()
                        + admitted_initialize.as_ref().map_or(0, |admitted| admitted.bytes),
                };
                let (status_tx, status_rx) = watch::channel(PongStatus::Active);
                Ok(IngressEffect::Opening(Box::new(PendingClientOpen {
                    key: client_key,
                    reservations,
                    event_sender: self.transport_event_tx.clone(),
                    client: ClientState {
                        connection_id,
                        writer: writer_tx,
                        disconnect_token,
                        last_activity_at: Instant::now(),
                        last_inbound_seq_id: None,
                        admitted_initializes,
                        status_tx,
                    },
                    writer_rx,
                    status_rx,
                    is_legacy: is_legacy_stream_id,
                    seq_id,
                    admitted_initialize,
                    message,
                    message_bytes,
                })))
            }
            ClientEvent::ClientMessageChunk { .. } | ClientEvent::Ack { .. } => Ok(IngressEffect::Ready),
            ClientEvent::Ping => {
                if !unknown_legacy_ping && let Some(client) = self.clients.get_mut(&client_key) {
                    client.last_activity_at = Instant::now();
                    let _ = client.status_tx.send(PongStatus::Active);
                    return Ok(IngressEffect::Ready);
                }

                self.send_unknown(client_id, stream_id);
                Ok(IngressEffect::Ready)
            }
            ClientEvent::ClientClosed => Ok(if self.close_client(&client_key, "peer_closed") {
                IngressEffect::Closing(client_key)
            } else {
                IngressEffect::Ready
            }),
            ClientEvent::ReassemblyRejected => {
                let closed = self.close_client(&client_key, "reassembly_capacity");
                self.send_unknown(client_id, stream_id);
                Ok(if closed { IngressEffect::Closing(client_key) } else { IngressEffect::Ready })
            }
        }
    }

    fn send_unknown(&mut self, client_id: ClientId, stream_id: StreamId) {
        // Unknown heartbeats are best effort. Waiting here would prevent the
        // reader from handling ACKs that free outbound capacity.
        let Some(cost) = super::status_replay_byte_cost(&client_id, &stream_id) else { return };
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
            replay_credit: Arc::new(super::ReplayCredit {
                _stream: Some(unknown),
                _global: slot,
                _bytes: bytes,
                attempted_frames: std::sync::atomic::AtomicUsize::new(0),
            }),
        }).is_ok() {
            let retired = self.replay_retired_tx.clone();
            self.unknown_expiry = Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                tokio::time::sleep(UNKNOWN_PONG_REPLAY_TTL).await;
                expired.cancel();
                retired.send_modify(|()| {});
            })));
        }
    }

    pub(super) fn finish_open(&mut self, opening: PendingClientOpen) -> Result<(), Stopped> {
        let PendingClientOpen {
            key: (client_id, stream_id),
            mut client,
            writer_rx,
            status_rx,
            is_legacy,
            seq_id,
            admitted_initialize,
            message,
            message_bytes,
            ..
        } = opening;
        let key = (client_id.clone(), stream_id.clone());
        let connection_id = client.connection_id;
        let writer = client.writer.clone();
        // ConnectionOpened was enqueued before publishing this route.
        self.join_set.spawn(Self::run_client_outbound(
            client_id.clone(),
            stream_id.clone(),
            connection_id,
            (self.data_lane.clone(), self.status_lane.clone()),
            writer_rx,
            status_rx,
            (client.disconnect_token.clone(), self.replay_retired_tx.clone()),
        ));
        client.last_activity_at = Instant::now();
        self.clients.insert(key.clone(), client);
        if is_legacy {
            self.legacy_stream_ids.insert(client_id, stream_id);
        }
        info!(?connection_id, "remote control client opened");
        if let Err(err) = self.forward_message(&writer, connection_id, message, message_bytes) {
            self.close_client(&key, "initialize_forward_failed");
            return Err(err);
        }
        if let Some(admitted_initialize) = admitted_initialize
            && let Some(client) = self.clients.get_mut(&key)
        {
            client.admitted_initializes.push(admitted_initialize);
        }
        self.record_inbound_message_delivery(&key, if is_legacy { None } else { seq_id });
        Ok(())
    }

    async fn run_client_outbound(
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
            let mut window = 1;
            loop {
                // While the stream lives only an ACK returns a permit, so having
                // had to wait for one is the evidence that widens the window.
                let awaited_ack = stream_slot.available_permits() == 0;
                let Ok(permit) = Arc::clone(&stream_slot).acquire_owned().await else { break };
                if awaited_ack && window < REMOTE_CONTROL_STREAM_REPLAY_WINDOW {
                    stream_slot.add_permits(1);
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
                let prepared = super::segment::PreparedServerMessage {
                    len: bytes,
                    bytes: encoded.streamed_len.is_none().then_some(encoded.bytes),
                };
                // Upstream staging retains its separate delivery credit until
                // this transfer to replay custody is complete.
                let _delivery_credit = encoded.delivery_credit;
                let message_observation_id = queued_message.remote_observation_id;
                if let Some(observation) = super::protocol::DeliveryObservation::new(&client_id, &stream_id, 0, None) {
                    let mut facts = super::protocol::response_observation(&queued_message.message);
                    facts["connection_id"] = connection_id.0.into();
                    facts["message_observation_id"] = serde_json::json!(message_observation_id);
                    facts["bytes"] = serde_json::json!(bytes);
                    observation.record("mobile_response_dequeued", facts);
                }
                let Some(cost) = super::replay_byte_cost(bytes, &client_id, &stream_id) else {
                    disconnect_token.cancel();
                    break;
                };
                let Some(replay_credit) = data_lane.acquire_credit(permit, cost).await else { break };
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
                let Some(cost) = super::status_replay_byte_cost(&client_id, &stream_id) else { continue };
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

    pub(super) fn expired_client_keys(&self) -> Vec<(ClientId, StreamId)> {
        let now = Instant::now();
        self
            .clients
            .iter()
            .filter_map(|(client_key, client)| {
                (!remote_control_client_is_alive(client, now)).then_some(client_key.clone())
            })
            .collect()
    }

    pub(super) fn record_ack_activity(
        &mut self,
        client_key: &(ClientId, StreamId),
        activity_at: Instant,
    ) {
        if let Some(client) = self.clients.get_mut(client_key) {
            client.last_activity_at = client.last_activity_at.max(activity_at);
        }
    }

    pub(super) fn close_client(
        &mut self,
        client_key: &ClientStreamKey,
        retirement_reason: &'static str,
    ) -> bool {
        let Some(client) = self.remove_client(client_key) else {
            return false;
        };
        observe_retirement(client.connection_id, retirement_reason);
        client.disconnect_token.cancel();
        self.replay_retired_tx.send_replace(());
        self.spawn_connection_closed(client_key.clone(), client.connection_id);
        true
    }

    fn remove_client(&mut self, client_key: &(ClientId, StreamId)) -> Option<ClientState> {
        self.stopped_writers.remove(client_key);
        let client = self.clients.remove(client_key)?;
        if self
            .legacy_stream_ids
            .get(&client_key.0)
            .is_some_and(|stream_id| stream_id == &client_key.1)
        {
            self.legacy_stream_ids.remove(&client_key.0);
        }
        Some(client)
    }

    fn forward_message(
        &self,
        writer: &mpsc::Sender<QueuedOutgoingMessage>,
        connection_id: ConnectionId,
        message: JSONRPCMessage,
        message_bytes: usize,
    ) -> Result<(), Stopped> {
        if crate::transport::enqueue_incoming_message_with_prepared_size(
            &self.transport_event_tx, writer, connection_id, message, message_bytes,
        ) {
            Ok(())
        } else {
            Err(Stopped)
        }
    }

    fn record_inbound_message_delivery(
        &mut self,
        client_key: &(ClientId, StreamId),
        seq_id: Option<u64>,
    ) {
        self.activity.record(&client_key.0);
        // Timed forwarding can fail, so only dedupe retries after app-server receives it.
        if let Some(seq_id) = seq_id
            && let Some(client) = self.clients.get_mut(client_key)
        {
            client.last_inbound_seq_id = Some(seq_id);
        }
    }

    fn spawn_connection_closed(&mut self, key: ClientStreamKey, connection_id: ConnectionId) {
        info!(
            connection_id = ?connection_id,
            "forwarding remote control connection closed transport event"
        );
        let transport_event_tx = self.transport_event_tx.clone();
        let transport_shutdown_token = self.transport_shutdown_token.clone();
        let task = self.cleanup.spawn(async move {
            let event = TransportEvent::ConnectionClosed { connection_id };
            let result = match transport_event_tx.try_send_unreserved(event) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(event)) => {
                    // Preserve cleanup across caller cancellation and reconnects, but
                    // do not retain a sender after the transport itself shuts down.
                    tokio::select! {
                        biased;
                        _ = transport_shutdown_token.cancelled() => return Ok(()),
                        result = transport_event_tx.send_unreserved(event) => result,
                    }
                }
                Err(mpsc::error::TrySendError::Closed(event)) => Err(mpsc::error::SendError(event)),
            };
            result.map_err(|_| {
                warn!(
                    transport_event = "connection_closed",
                    "remote control transport event receiver dropped"
                );
                Stopped
            })
        });
        self.closing.insert(task.id(), key);
    }
}

fn observe_retirement(connection_id: ConnectionId, retirement_reason: &'static str) {
    info!(?connection_id, retirement_reason, "retiring remote control client");
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record(
            "mobile_connection_retired", "", "", &format!("connection-{}", connection_id.0),
            serde_json::json!({"schema_version":1, "connection_id":connection_id.0,
                "reason":retirement_reason, "boundary":"server_retirement_not_phone_cause"}),
        );
    }
}

fn remote_control_message_starts_connection(message: &JSONRPCMessage) -> bool {
    matches!(
        message,
        JSONRPCMessage::Request(codex_app_server_protocol_types::JSONRPCRequest { method, .. })
            if method == "initialize"
    )
}

fn remote_control_client_is_alive(client: &ClientState, now: Instant) -> bool {
    now.duration_since(client.last_activity_at) < REMOTE_CONTROL_CLIENT_IDLE_TIMEOUT
}

