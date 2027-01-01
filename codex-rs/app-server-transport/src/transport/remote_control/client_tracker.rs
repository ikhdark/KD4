mod outbound;

use self::outbound::OutboundLane;
use self::outbound::UnknownNotice;
use super::CHANNEL_CAPACITY;
use super::TransportEvent;
use super::next_connection_id;
use super::protocol::ClientEnvelope;
pub use super::protocol::ClientEvent;
pub use super::protocol::ClientId;
use super::protocol::ClientStreamChange;
use super::protocol::PongStatus;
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

const EVENT_RECEIVER_DROPPED: &str = "remote control transport event receiver dropped";

const MAX_REMOTE_CONTROL_CLIENTS: usize = 4096;
const REMOTE_CONTROL_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Clients ping every 30 seconds at most. One that opened a newer stream and
/// let two pings of the old one pass has moved on and will not return to it.
const REMOTE_CONTROL_SUPERSEDED_IDLE_TIMEOUT: Duration = Duration::from_secs(75);
pub(crate) const REMOTE_CONTROL_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const REMOTE_CONTROL_TRANSPORT_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) struct Stopped;

pub(super) enum RetirementReason {
    TransportRetired,
    InitializeHistoryFull,
    Reinitialized,
    PeerClosed,
    ReassemblyCapacity,
    InitializeForwardFailed,
    OutboundStopped,
    IdleExpired { superseded: bool },
}

impl RetirementReason {
    fn as_str(&self) -> &'static str {
        match self {
            Self::TransportRetired => "transport_retired",
            Self::InitializeHistoryFull => "initialize_history_full",
            Self::Reinitialized => "reinitialized",
            Self::PeerClosed => "peer_closed",
            Self::ReassemblyCapacity => "reassembly_capacity",
            Self::InitializeForwardFailed => "initialize_forward_failed",
            Self::OutboundStopped => "outbound_stopped",
            Self::IdleExpired { .. } => "idle_expired",
        }
    }
}

struct ClientState {
    connection_id: ConnectionId,
    writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_token: CancellationToken,
    opened_at: Instant,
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

pub(super) type ClientStreamKey = (ClientId, StreamId);

pub(super) enum IngressTrackerEvent {
    WriterStopped,
    Closed(ClientStreamKey),
}

pub(super) enum IngressEffect {
    Ready,
    /// The message named a stream that is gone, so nobody received it.
    Undeliverable(ClientStreamKey),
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
    names_no_stream: bool,
    replaces: Option<ConnectionId>,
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
            replaces: self.replaces,
        };
        match timeout(
            REMOTE_CONTROL_TRANSPORT_EVENT_SEND_TIMEOUT,
            self.event_sender.send_unreserved(event),
        ).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                warn!(transport_event = "connection_opened", "{EVENT_RECEIVER_DROPPED}");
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
    assigned_stream_ids: HashMap<ClientId, StreamId>,
    // The (client, stream) pair is still the replay key. An unknown
    // heartbeat must not allocate another sequence identity for the same client.
    unknown_client_stream_id: StreamId,
    join_set: JoinSet<(ClientId, StreamId, ConnectionId)>,
    // A physical socket can end after joining a writer but before committing
    // earlier ingress on its route. Retain that retirement with the clients.
    stopped_writers: HashSet<ClientStreamKey>,
    cleanup: JoinSet<Result<(), Stopped>>,
    closing: HashMap<Id, ClientStreamKey>,
    data_lane: OutboundLane,
    status_lane: OutboundLane,
    unknown: HashMap<ClientId, UnknownNotice>,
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
            assigned_stream_ids: HashMap::new(),
            unknown_client_stream_id: StreamId::new_random(),
            join_set: JoinSet::new(),
            stopped_writers: HashSet::new(),
            cleanup: JoinSet::new(),
            closing: HashMap::new(),
            data_lane: OutboundLane::new(server_event_tx, super::REPLAY_BYTE_BUDGET),
            status_lane: OutboundLane::new(server_status_tx, super::STATUS_REPLAY_BYTE_BUDGET),
            unknown: HashMap::new(),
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
        self.assigned_stream_ids.clear();
        self.unknown_client_stream_id = StreamId::new_random();
        for (key, client) in clients {
            observe_retirement(client.connection_id, RetirementReason::TransportRetired);
            client.disconnect_token.cancel();
            self.spawn_connection_closed(key, client.connection_id);
        }
        self.replay_retired_tx.send_replace(());
    }

    // An operation without a stream ID may alias the assigned ID. Explicit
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
        let Some(stream_id) = stream_id.or_else(|| self.assigned_stream_id(client_id)) else {
            return false;
        };
        self.clients
            .contains_key(&(client_id.clone(), stream_id.clone()))
    }

    pub(super) fn assigned_stream_id(&self, client_id: &ClientId) -> Option<&StreamId> {
        self.assigned_stream_ids.get(client_id)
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
        let names_no_stream = stream_id.is_none();
        let is_initialize = event.stream_change() == Some(ClientStreamChange::Initialize);
        let unknown_client = names_no_stream
            && !is_initialize
            && matches!(
                &event,
                ClientEvent::Ping | ClientEvent::ClientMessage { .. } | ClientEvent::InvalidMessage { .. }
            )
            && self.assigned_stream_id(&client_id).is_none();
        let stream_id = match stream_id {
            Some(stream_id) => stream_id,
            None if is_initialize => {
                // TODO(ruslan): delete this fallback once all clients are updated to send stream_id.
                self.assigned_stream_id(&client_id)
                    .cloned()
                    .unwrap_or_else(StreamId::new_random)
            }
            None => self
                .assigned_stream_id(&client_id)
                .cloned()
                .unwrap_or_else(|| {
                    if unknown_client {
                        self.unknown_client_stream_id.clone()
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
                        // The identities only serve to recognize repeats. Retire
                        // this stream and tell its client, which then opens a
                        // new one; unrelated streams keep theirs. The reader
                        // still commits the envelope in receive order.
                        warn!("remote control initialize replay identity capacity reached; retiring the stream");
                        let closed = self.close_client(&client_key, RetirementReason::InitializeHistoryFull);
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
                    self.close_client(&client_key, RetirementReason::Reinitialized);
                }

                if let Some(connection_id) = self.clients.get_mut(&client_key).map(|client| {
                    client.last_activity_at = Instant::now();
                    client.connection_id
                }) {
                    self.forward_message(connection_id, message, message_bytes)?;
                    self.record_inbound_message_delivery(&client_key, seq_id);
                    return Ok(IngressEffect::Ready);
                }

                if !is_initialize {
                    return Ok(IngressEffect::Undeliverable(client_key));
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
                let replaces = self.clients.iter()
                    .filter(|((client, _), _)| client == &client_key.0)
                    .max_by_key(|(_, client)| client.opened_at)
                    .map(|(_, client)| client.connection_id);
                let (status_tx, status_rx) = watch::channel(PongStatus::Active);
                Ok(IngressEffect::Opening(Box::new(PendingClientOpen {
                    key: client_key,
                    reservations,
                    event_sender: self.transport_event_tx.clone(),
                    client: ClientState {
                        connection_id,
                        writer: writer_tx,
                        disconnect_token,
                        opened_at: Instant::now(),
                        last_activity_at: Instant::now(),
                        last_inbound_seq_id: None,
                        admitted_initializes,
                        status_tx,
                    },
                    writer_rx,
                    status_rx,
                    names_no_stream,
                    replaces,
                    seq_id,
                    admitted_initialize,
                    message,
                    message_bytes,
                })))
            }
            ClientEvent::InvalidMessage { request_id, problem } => {
                let Some(client) = self.clients.get_mut(&client_key) else {
                    return Ok(IngressEffect::Undeliverable(client_key));
                };
                client.last_activity_at = Instant::now();
                if seq_id.is_some_and(|seq_id| client.last_inbound_seq_id.is_some_and(|last| last >= seq_id)) {
                    return Ok(IngressEffect::Ready);
                }
                // The RPC owner validates the request ID.
                let connection_id = client.connection_id;
                crate::transport::enqueue_request_rejection(
                    &self.transport_event_tx,
                    connection_id,
                    request_id,
                    codex_app_server_protocol_types::JSONRPCErrorError {
                        code: codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE,
                        message: problem,
                        data: None,
                    },
                ).map_err(|_| Stopped)?;
                self.record_inbound_message_delivery(&client_key, seq_id);
                Ok(IngressEffect::Ready)
            }
            ClientEvent::ClientMessageChunk { .. } | ClientEvent::Ack { .. } => Ok(IngressEffect::Ready),
            ClientEvent::Ping => {
                if !unknown_client && let Some(client) = self.clients.get_mut(&client_key) {
                    client.last_activity_at = Instant::now();
                    let _ = client.status_tx.send(PongStatus::Active);
                    return Ok(IngressEffect::Ready);
                }

                self.send_unknown(client_id, stream_id);
                Ok(IngressEffect::Ready)
            }
            ClientEvent::ClientClosed => Ok(if self.close_client(&client_key, RetirementReason::PeerClosed) {
                IngressEffect::Closing(client_key)
            } else {
                IngressEffect::Ready
            }),
            ClientEvent::ReassemblyRejected => {
                let closed = self.close_client(&client_key, RetirementReason::ReassemblyCapacity);
                self.send_unknown(client_id, stream_id);
                Ok(if closed { IngressEffect::Closing(client_key) } else { IngressEffect::Ready })
            }
        }
    }

    pub(super) fn finish_open(&mut self, opening: PendingClientOpen) -> Result<(), Stopped> {
        let PendingClientOpen {
            key: (client_id, stream_id),
            mut client,
            writer_rx,
            status_rx,
            names_no_stream,
            seq_id,
            admitted_initialize,
            message,
            message_bytes,
            ..
        } = opening;
        let key = (client_id.clone(), stream_id.clone());
        let connection_id = client.connection_id;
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
        if names_no_stream {
            self.assigned_stream_ids.insert(client_id, stream_id);
        }
        info!(?connection_id, "remote control client opened");
        if let Err(err) = self.forward_message(connection_id, message, message_bytes) {
            self.close_client(&key, RetirementReason::InitializeForwardFailed);
            return Err(err);
        }
        if let Some(admitted_initialize) = admitted_initialize
            && let Some(client) = self.clients.get_mut(&key)
        {
            client.admitted_initializes.push(admitted_initialize);
        }
        self.record_inbound_message_delivery(&key, if names_no_stream { None } else { seq_id });
        Ok(())
    }

    /// Streams to retire, and whether a newer stream of their client ended them early.
    pub(super) fn expired_client_keys(&self) -> Vec<(ClientStreamKey, bool)> {
        let now = Instant::now();
        let mut newest = HashMap::<&ClientId, Instant>::new();
        for ((client_id, _), client) in &self.clients {
            let opened_at = newest.entry(client_id).or_insert(client.opened_at);
            *opened_at = (*opened_at).max(client.opened_at);
        }
        self
            .clients
            .iter()
            .filter_map(|(client_key, client)| {
                let superseded = newest[&client_key.0] > client.last_activity_at;
                let limit = if superseded {
                    REMOTE_CONTROL_SUPERSEDED_IDLE_TIMEOUT
                } else {
                    REMOTE_CONTROL_CLIENT_IDLE_TIMEOUT
                };
                (now.duration_since(client.last_activity_at) >= limit)
                    .then(|| (client_key.clone(), superseded))
            })
            .collect()
    }

    pub(super) fn record_activity(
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
        retirement_reason: RetirementReason,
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

    /// Retires a stream whose output stopped and tells its client at once,
    /// rather than leaving a stale screen until the client's next ping.
    pub(super) fn close_stopped_client(&mut self, client_key: &ClientStreamKey) {
        // A stream refused right after it opened must not invite another.
        let established = self.clients.get(client_key)
            .is_some_and(|client| client.opened_at.elapsed() >= REMOTE_CONTROL_IDLE_SWEEP_INTERVAL);
        if self.close_client(client_key, RetirementReason::OutboundStopped) && established {
            self.send_unknown(client_key.0.clone(), client_key.1.clone());
        }
    }

    fn remove_client(&mut self, client_key: &(ClientId, StreamId)) -> Option<ClientState> {
        self.stopped_writers.remove(client_key);
        let client = self.clients.remove(client_key)?;
        if self
            .assigned_stream_ids
            .get(&client_key.0)
            .is_some_and(|stream_id| stream_id == &client_key.1)
        {
            self.assigned_stream_ids.remove(&client_key.0);
        }
        Some(client)
    }

    fn forward_message(
        &self,
        connection_id: ConnectionId,
        message: JSONRPCMessage,
        message_bytes: usize,
    ) -> Result<(), Stopped> {
        if crate::transport::enqueue_incoming_message_with_prepared_size(
            &self.transport_event_tx, connection_id, message, message_bytes,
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
            transport_event_tx
                .send_connection_closed(connection_id, &transport_shutdown_token)
                .await
                .map_err(|_| {
                    warn!(
                        transport_event = "connection_closed",
                        "{EVENT_RECEIVER_DROPPED}"
                    );
                    Stopped
                })
        });
        self.closing.insert(task.id(), key);
    }
}

fn observe_retirement(connection_id: ConnectionId, reason: RetirementReason) {
    let retirement_reason = reason.as_str();
    let superseded = matches!(reason, RetirementReason::IdleExpired { superseded: true });
    info!(?connection_id, retirement_reason, superseded, "retiring remote control client");
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record(
            "mobile_connection_retired", "", "", &format!("connection-{}", connection_id.0),
            serde_json::json!({"schema_version":1, "connection_id":connection_id.0,
                "reason":retirement_reason, "superseded":superseded, "boundary":"server_retirement_not_phone_cause"}),
        );
    }
}


