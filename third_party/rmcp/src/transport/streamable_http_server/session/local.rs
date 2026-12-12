use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    num::ParseIntError,
    sync::Arc,
    time::Duration,
};

use futures::{FutureExt, Stream, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use thiserror::Error;
use tokio::{
    sync::{
        mpsc::{Receiver, Sender},
        oneshot,
    },
    time::Instant,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::instrument;

use crate::{
    RoleServer,
    model::{
        CancelledNotification, CancelledNotificationParam, ClientJsonRpcMessage,
        ClientNotification, ClientRequest, JsonRpcNotification, JsonRpcRequest, Notification,
        ProgressNotificationParam, ProgressToken, RequestId, ServerJsonRpcMessage,
        ServerNotification,
    },
    transport::{
        WorkerTransport,
        common::server_side_http::{SessionId, session_id},
        worker::{Worker, WorkerContext, WorkerQuitReason, WorkerSendRequest},
    },
};

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct LocalSessionManager {
    pub sessions: tokio::sync::RwLock<HashMap<SessionId, LocalSessionHandle>>,
    pub session_config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
}

impl LocalSessionManager {
    /// Configure this session manager to use a shared event store.
    ///
    /// Legacy session streams require the store's session-scoped persistence
    /// and replay methods. Stateless streams use its unscoped methods.
    pub fn with_event_store(mut self, event_store: Arc<dyn EventStore>) -> Self {
        self.event_store = Some(event_store);
        self
    }

    /// Clone the session handle out of the map, so the lock is released
    /// before the caller waits on the session worker.
    async fn session_handle(
        &self,
        id: &SessionId,
    ) -> Result<LocalSessionHandle, LocalSessionManagerError> {
        self.sessions
            .read()
            .await
            .get(id)
            .filter(|handle| !handle.lifetime.is_cancelled())
            .cloned()
            .ok_or_else(|| LocalSessionManagerError::SessionNotFound(id.clone()))
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LocalSessionManagerError {
    #[error("Session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("Session error: {0}")]
    SessionError(#[from] SessionError),
    #[error("Invalid event id: {0}")]
    InvalidEventId(#[from] EventIdParseError),
}
impl SessionManager for LocalSessionManager {
    type Error = LocalSessionManagerError;
    type Transport = WorkerTransport<LocalSessionWorker>;
    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let id = session_id();
        let (handle, worker) = create_local_session_with_event_store(
            id.clone(),
            self.session_config.clone(),
            self.event_store.clone(),
        );
        let mut sessions = self.sessions.write().await;
        // Direct SessionManager users may not have a Tower worker to report exit.
        sessions.retain(|_, handle| !handle.lifetime.is_cancelled());
        sessions.insert(id.clone(), handle);
        Ok((id, WorkerTransport::spawn(worker)))
    }
    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        let handle = self.session_handle(id).await?;
        let response = handle.initialize(message).await?;
        Ok(response)
    }
    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let handle = {
            let mut sessions = self.sessions.write().await;
            sessions.remove(id)
        };
        if let Some(handle) = handle {
            match handle.close().await {
                // Worker already exited — nothing left to clean up.
                Ok(()) | Err(SessionError::SessionServiceTerminated) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    async fn session_worker_finished(&self, id: &SessionId) -> Result<(), Self::Error> {
        let mut sessions = self.sessions.write().await;
        // An earlier worker can finish after a durable restore published a
        // replacement. Decide whether to remove under the same map lock.
        if sessions
            .get(id)
            .is_some_and(|handle| handle.lifetime.is_cancelled())
        {
            sessions.remove(id);
        }
        Ok(())
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let sessions = self.sessions.read().await;
        Ok(sessions
            .get(id)
            .is_some_and(|handle| !handle.lifetime.is_cancelled()))
    }
    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let handle = self.session_handle(id).await?;
        let receiver = handle.establish_request_stream(message).await?;
        Ok(ReceiverStream::new(receiver.inner))
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        self.create_standalone_stream_with_retry(id, self.session_config.sse_retry)
            .await
    }

    async fn create_standalone_stream_with_retry(
        &self,
        id: &SessionId,
        retry: Option<Duration>,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let handle = self.session_handle(id).await?;
        let receiver = handle.establish_common_channel_with_retry(retry).await?;
        let prelude = receiver.common_prelude;
        let mut priming = prelude.as_ref().and_then(|p| p.priming.clone());
        let mut replay = match prelude.and_then(|p| p.persisted_replay) {
            Some((anchor, through)) => {
                let event_store = self
                    .event_store
                    .as_ref()
                    .expect("actor's configured event store");
                let stream = event_store
                    .replay_session_events_after(id, &anchor)
                    .await
                    .map_err(SessionError::EventStore)?;
                Some((stream, through))
            }
            None => None,
        };
        let mut live = Some(ReceiverStream::new(receiver.inner));
        Ok(futures::stream::poll_fn(move |cx| {
            use std::{pin::Pin, task::Poll};
            if let Some(priming) = priming.take() {
                return Poll::Ready(Some(priming));
            }
            if let Some((stored, through)) = &mut replay {
                return match stored.as_mut().poll_next(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(event)) => {
                        if event.event_id.as_ref() == Some(through) {
                            replay = None;
                        }
                        Poll::Ready(Some(event))
                    }
                    Poll::Ready(None) => {
                        // Do not switch to live if the backend did not supply
                        // the entire committed prefix of this same stream.
                        replay = None;
                        live = None;
                        Poll::Ready(None)
                    }
                };
            }
            live.as_mut()
                .map_or(Poll::Ready(None), |live| Pin::new(live).poll_next(cx))
        }))
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let handle = self.session_handle(id).await?;
        if let Some(event_store) = &self.event_store {
            let lifetime = handle.lifetime;
            let stream = tokio::select! {
                biased;
                _ = lifetime.cancelled() => return Err(SessionError::SessionServiceTerminated.into()),
                stream = event_store.replay_session_events_after(id, &last_event_id) => {
                    stream.map_err(SessionError::EventStore)?
                }
            };
            return Ok(stream.take_until(lifetime.cancelled_owned()).left_stream());
        }
        let receiver = handle.resume(last_event_id.parse()?).await?;
        Ok(ReceiverStream::new(receiver.inner).right_stream())
    }

    fn classify_resume_error(&self, error: &Self::Error) -> ResumeErrorKind {
        match error {
            LocalSessionManagerError::SessionError(SessionError::EventStore(error))
                if !error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::Unsupported
                    )
                }) =>
            {
                ResumeErrorKind::TemporaryBackendFailure
            }
            _ => ResumeErrorKind::Unavailable,
        }
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        let handle = self.session_handle(id).await?;
        handle.push_message(message, None).await?;
        Ok(())
    }

    async fn restore_session(
        &self,
        id: SessionId,
    ) -> Result<RestoreOutcome<Self::Transport>, Self::Error> {
        let mut sessions = self.sessions.write().await;
        if sessions
            .get(&id)
            .is_some_and(|handle| !handle.lifetime.is_cancelled())
        {
            // A concurrent request already restored this session.
            return Ok(RestoreOutcome::AlreadyPresent);
        }
        let (handle, worker) = create_local_session_with_event_store(
            id.clone(),
            self.session_config.clone(),
            self.event_store.clone(),
        );
        sessions.insert(id, handle);
        Ok(RestoreOutcome::Restored(WorkerTransport::spawn(worker)))
    }

    fn event_store(&self) -> Option<Arc<dyn EventStore>> {
        self.event_store.clone()
    }
}

/// `<index>/request_id>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventId {
    http_request_id: Option<HttpRequestId>,
    index: usize,
}

impl std::fmt::Display for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.index)?;
        match &self.http_request_id {
            Some(http_request_id) => write!(f, "/{http_request_id}"),
            None => write!(f, ""),
        }
    }
}

#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum EventIdParseError {
    #[error("Invalid index: {0}")]
    InvalidIndex(ParseIntError),
    #[error("Invalid numeric request id: {0}")]
    InvalidNumericRequestId(ParseIntError),
    #[error("Missing request id type")]
    InvalidRequestIdType,
    #[error("Missing request id")]
    MissingRequestId,
}

impl std::str::FromStr for EventId {
    type Err = EventIdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((index, request_id)) = s.split_once("/") {
            let index = usize::from_str(index).map_err(EventIdParseError::InvalidIndex)?;
            let request_id =
                u64::from_str(request_id).map_err(EventIdParseError::InvalidNumericRequestId)?;
            Ok(EventId {
                http_request_id: Some(request_id),
                index,
            })
        } else {
            let index = usize::from_str(s).map_err(EventIdParseError::InvalidIndex)?;
            Ok(EventId {
                http_request_id: None,
                index,
            })
        }
    }
}

use super::{
    EventStore, EventStoreError, RestoreOutcome, ResumeErrorKind, ServerSseMessage, SessionManager,
    StreamId,
};

struct CachedTx {
    tx: Option<Sender<ServerSseMessage>>,
    cache: VecDeque<ServerSseMessage>,
    http_request_id: Option<HttpRequestId>,
    capacity: usize,
    next_index: usize,
    stream_id: StreamId,
    session_id: SessionId,
    event_store: Option<Arc<dyn EventStore>>,
    // Metadata only. The EventStore owns durable payloads and opaque IDs.
    common_anchor: Option<String>,
    last_stored_id: Option<String>,
}

impl CachedTx {
    fn new(
        tx: Option<Sender<ServerSseMessage>>,
        capacity: usize,
        http_request_id: Option<HttpRequestId>,
        starting_index: usize,
        stream_id: StreamId,
        session_id: SessionId,
        event_store: Option<Arc<dyn EventStore>>,
    ) -> Self {
        Self {
            cache: VecDeque::new(),
            capacity,
            tx,
            http_request_id,
            next_index: starting_index,
            stream_id,
            session_id,
            event_store,
            common_anchor: None,
            last_stored_id: None,
        }
    }
    fn new_common(
        capacity: usize,
        session_id: &SessionId,
        event_store: Option<Arc<dyn EventStore>>,
    ) -> Self {
        // Index 0 is the common stream's initial boundary, before any data.
        Self::new(
            None,
            capacity,
            None,
            1,
            format!("{session_id}:common"),
            session_id.clone(),
            event_store,
        )
    }

    fn has_receiver(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    async fn ensure_common_anchor(&mut self) -> Result<(), SessionError> {
        if let Some(event_store) = &self.event_store
            && self.common_anchor.is_none()
        {
            let id = event_store
                .store_session_event(
                    &self.session_id,
                    &self.stream_id,
                    &ServerSseMessage::default(),
                )
                .await
                .map_err(SessionError::EventStore)?;
            self.common_anchor = Some(id);
        }
        Ok(())
    }

    async fn send(&mut self, message: ServerJsonRpcMessage) -> Result<(), SessionError> {
        self.store_cache_and_send(ServerSseMessage::from_message(message))
            .await
    }

    async fn send_priming(&mut self, retry: Duration) -> Result<(), SessionError> {
        self.store_cache_and_send(ServerSseMessage::retry(retry))
            .await
    }

    async fn store_cache_and_send(
        &mut self,
        mut event: ServerSseMessage,
    ) -> Result<(), SessionError> {
        if self.http_request_id.is_none() {
            self.ensure_common_anchor().await?;
        }
        if let Some(event_store) = &self.event_store {
            let event_id = event_store
                .store_session_event(&self.session_id, &self.stream_id, &event)
                .await
                .map_err(SessionError::EventStore)?;
            if self.http_request_id.is_none() {
                self.last_stored_id = Some(event_id.clone());
            }
            event.event_id = Some(event_id);
        } else {
            let index = self.next_index;
            self.next_index = index.checked_add(1).ok_or(SessionError::InvalidEventId)?;
            event.event_id = Some(
                EventId {
                    http_request_id: self.http_request_id,
                    index,
                }
                .to_string(),
            );
            if self.cache.len() == self.capacity {
                self.cache.pop_front();
            }
            self.cache.push_back(event.clone());
        }
        if let Some(tx) = &self.tx
            && let Err(error) = tx.try_send(event)
        {
            // Never block the session control loop on an SSE consumer. Closing
            // this sender lets the client drain its queued prefix and reconnect.
            // The failed event (and subsequent events) remain in replay storage.
            let full = matches!(error, tokio::sync::mpsc::error::TrySendError::Full(_));
            tracing::trace!(full, "detaching unavailable SSE receiver");
            self.tx = None;
        }
        Ok(())
    }

    fn front_index(&self) -> usize {
        self.next_index - self.cache.len()
    }

    fn replay_offset(&self, cursor: usize) -> Result<usize, SessionError> {
        let front = self.front_index();
        if self.event_store.is_some()
            || cursor >= self.next_index
            || cursor < front.saturating_sub(1)
        {
            return Err(SessionError::InvalidEventId);
        }
        Ok(cursor.saturating_add(1).saturating_sub(front))
    }

    fn replay_into(
        &self,
        tx: &Sender<ServerSseMessage>,
        offset: usize,
    ) -> Result<(), SessionError> {
        // Only used with a fresh channel as large as this bounded cache.
        for event in self.cache.iter().skip(offset) {
            tx.try_send(event.clone())
                .map_err(|_| SessionError::ChannelClosed(self.http_request_id))?;
        }
        Ok(())
    }
}

struct HttpRequestWise {
    resources: HashSet<ResourceKey>,
    tx: CachedTx,
    completed_at: Option<Instant>,
    active_deadline: Option<Instant>,
    unbound_watch: Option<DropGuard>,
}

type HttpRequestId = u64;
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum ResourceKey {
    McpRequestId(RequestId),
    ProgressToken(ProgressToken),
}

pub struct LocalSessionWorker {
    id: SessionId,
    next_http_request_id: HttpRequestId,
    tx_router: HashMap<HttpRequestId, HttpRequestWise>,
    resource_router: HashMap<ResourceKey, HttpRequestId>,
    completed_deadlines: VecDeque<(Instant, HttpRequestId)>,
    active_deadlines: BTreeSet<(Instant, HttpRequestId)>,
    unbound_watches: FuturesUnordered<BoxFuture<'static, Option<HttpRequestId>>>,
    common: CachedTx,
    /// Shadow senders for secondary SSE streams (e.g. from POST EventSource
    /// reconnections). These keep the HTTP connections alive via SSE keep-alive
    /// without receiving notifications, preventing MCP clients from entering
    /// infinite reconnect loops when multiple EventSource connections compete
    /// to replace the common channel.
    shadow_txs: Vec<Sender<ServerSseMessage>>,
    event_rx: Receiver<SessionEvent>,
    _lifetime_guard: DropGuard,
    session_config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
}

impl LocalSessionWorker {
    pub fn id(&self) -> &SessionId {
        &self.id
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SessionError {
    #[error("Invalid request id: {0}")]
    DuplicatedRequestId(HttpRequestId),
    #[error("Channel closed: {0:?}")]
    ChannelClosed(Option<HttpRequestId>),
    #[error("Cannot parse event id: {0}")]
    EventIdParseError(#[from] EventIdParseError),
    #[error("Session service terminated")]
    SessionServiceTerminated,
    #[error("Invalid event id")]
    InvalidEventId,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Event store error: {0}")]
    EventStore(#[source] EventStoreError),
}

impl From<SessionError> for std::io::Error {
    fn from(value: SessionError) -> Self {
        match value {
            SessionError::Io(io) => io,
            _ => std::io::Error::other(format!("Session error: {value}")),
        }
    }
}

enum OutboundChannel {
    RequestWise { id: HttpRequestId, close: bool },
    Common,
}
#[derive(Debug)]
#[non_exhaustive]
pub struct StreamableHttpMessageReceiver {
    pub http_request_id: Option<HttpRequestId>,
    pub inner: Receiver<ServerSseMessage>,
    common_prelude: Option<CommonPrelude>,
}

#[derive(Debug)]
struct CommonPrelude {
    priming: Option<ServerSseMessage>,
    persisted_replay: Option<(String, String)>,
}

impl LocalSessionWorker {
    fn remove_request_wise_channel(&mut self, id: HttpRequestId) {
        if let Some(channel) = self.tx_router.remove(&id) {
            if let Some(deadline) = channel.active_deadline {
                self.active_deadlines.remove(&(deadline, id));
            }
            for resource in channel.resources {
                if self.resource_router.get(&resource) == Some(&id) {
                    self.resource_router.remove(&resource);
                }
            }
        }
    }

    fn complete_request_wise_channel(&mut self, id: HttpRequestId) {
        if self.event_store.is_some() || self.session_config.completed_cache_ttl.is_zero() {
            self.remove_request_wise_channel(id);
            return;
        }
        let Some(channel) = self.tx_router.get_mut(&id) else {
            return;
        };
        if channel.completed_at.is_some() {
            return;
        }
        tracing::debug!(id, "close http request wise channel");
        let now = Instant::now();
        channel.completed_at = Some(now);
        if let Some(deadline) = channel.active_deadline.take() {
            self.active_deadlines.remove(&(deadline, id));
        }
        channel.unbound_watch = None;
        channel.tx.tx = None;
        for resource in channel.resources.drain() {
            if self.resource_router.get(&resource) == Some(&id) {
                self.resource_router.remove(&resource);
            }
        }
        if let Some(deadline) = now.checked_add(self.session_config.completed_cache_ttl) {
            self.completed_deadlines.push_back((deadline, id));
        }
    }

    fn unregister_resource(&mut self, resource: &ResourceKey) {
        let Some(id) = self.resource_router.remove(resource) else {
            return;
        };
        tracing::trace!(?resource, id, "unregister resource");
        let Some(channel) = self.tx_router.get_mut(&id) else {
            return;
        };
        channel.resources.remove(resource);
        if channel.resources.is_empty() || matches!(resource, ResourceKey::McpRequestId(_)) {
            self.complete_request_wise_channel(id);
        }
    }

    fn register_resource(&mut self, resource: ResourceKey, http_request_id: HttpRequestId) {
        tracing::trace!(?resource, http_request_id, "register resource");
        if let Some(channel) = self.tx_router.get_mut(&http_request_id)
            && channel.completed_at.is_none()
        {
            channel.unbound_watch = None;
            channel.resources.insert(resource.clone());
            self.resource_router.insert(resource, http_request_id);
        }
    }
    fn register_request(
        &mut self,
        request: &JsonRpcRequest<ClientRequest>,
        http_request_id: HttpRequestId,
    ) {
        use crate::model::GetMeta;
        self.register_resource(
            ResourceKey::McpRequestId(request.id.clone()),
            http_request_id,
        );
        if let Some(progress_token) = request.request.get_meta().get_progress_token() {
            self.register_resource(
                ResourceKey::ProgressToken(progress_token.clone()),
                http_request_id,
            );
        }
        self.refresh_active_deadline(http_request_id);
    }

    fn refresh_active_deadline(&mut self, id: HttpRequestId) {
        let Some(idle) = self.session_config.keep_alive else {
            return;
        };
        let Some(channel) = self.tx_router.get_mut(&id) else {
            return;
        };
        if channel.completed_at.is_some() || channel.resources.is_empty() {
            return;
        }
        if let Some(previous) = channel.active_deadline.take() {
            self.active_deadlines.remove(&(previous, id));
        }
        let timeout = idle.max(self.session_config.active_request_keep_alive);
        if let Some(deadline) = Instant::now().checked_add(timeout) {
            self.active_deadlines.insert((deadline, id));
            channel.active_deadline = Some(deadline);
        }
    }

    fn expire_active_request(&mut self) -> Option<Option<RequestId>> {
        let &(deadline, id) = self.active_deadlines.first()?;
        if deadline > Instant::now() {
            return None;
        }
        let request_id = self.tx_router.get(&id).and_then(|channel| {
            channel.resources.iter().find_map(|resource| {
                if let ResourceKey::McpRequestId(request_id) = resource
                    && self.resource_router.get(resource) == Some(&id)
                {
                    Some(request_id.clone())
                } else {
                    None
                }
            })
        });
        // Reuse ordinary cancellation's replay lifetime: keep already sent
        // events available to resume, but do not keep the request stream open.
        tracing::debug!(id, "retiring inactive request stream");
        self.complete_request_wise_channel(id);
        Some(request_id)
    }
    fn catch_cancellation_notification(
        &mut self,
        notification: &JsonRpcNotification<ClientNotification>,
    ) {
        if let ClientNotification::CancelledNotification(n) = &notification.notification
            && let Some(request_id) = n.params.request_id.clone()
        {
            let resource = ResourceKey::McpRequestId(request_id);
            self.unregister_resource(&resource);
        }
    }
    fn evict_expired_channels(&mut self) {
        let now = Instant::now();
        while let Some(&(deadline, id)) = self.completed_deadlines.front() {
            if deadline > now {
                break;
            }
            self.completed_deadlines.pop_front();
            // A manual close may already have removed this entry.
            self.remove_request_wise_channel(id);
        }
    }

    fn watch_unbound_receiver(&mut self, id: HttpRequestId, tx: Sender<ServerSseMessage>) {
        let cancel = CancellationToken::new();
        self.tx_router
            .get_mut(&id)
            .expect("channel just allocated")
            .unbound_watch = Some(cancel.clone().drop_guard());
        let tx = tx.downgrade();
        self.unbound_watches.push(
            async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    _ = async {
                        if let Some(tx) = tx.upgrade() {
                            tx.closed().await;
                        }
                    } => Some(id),
                }
            }
            .boxed(),
        );
    }

    fn next_http_request_id(&mut self) -> HttpRequestId {
        let id = self.next_http_request_id;
        self.next_http_request_id = self.next_http_request_id.wrapping_add(1);
        id
    }
    async fn establish_request_wise_channel(
        &mut self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let http_request_id = self.next_http_request_id();
        let (tx, rx) = tokio::sync::mpsc::channel(self.session_config.channel_capacity);
        let mut cached_tx = CachedTx::new(
            Some(tx.clone()),
            self.session_config.channel_capacity,
            Some(http_request_id),
            0,
            uuid::Uuid::new_v4().to_string(),
            self.id.clone(),
            self.event_store.clone(),
        );
        if let Some(retry) = self.session_config.sse_retry {
            cached_tx.send_priming(retry).await?;
        }
        self.tx_router.insert(
            http_request_id,
            HttpRequestWise {
                resources: Default::default(),
                tx: cached_tx,
                completed_at: None,
                active_deadline: None,
                unbound_watch: None,
            },
        );
        self.watch_unbound_receiver(http_request_id, tx);
        tracing::debug!(http_request_id, "establish new request wise channel");
        Ok(StreamableHttpMessageReceiver {
            http_request_id: Some(http_request_id),
            inner: rx,
            common_prelude: None,
        })
    }
    async fn handoff_request_wise_channel(
        &mut self,
        mut responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    ) -> Option<HttpRequestId> {
        let result = tokio::select! {
            biased;
            _ = responder.closed() => return None,
            result = self.establish_request_wise_channel() => result,
        };
        let id = result
            .as_ref()
            .ok()
            .and_then(|receiver| receiver.http_request_id);
        if responder.send(result).is_err() {
            if let Some(id) = id {
                self.remove_request_wise_channel(id);
            }
            return None;
        }
        id
    }

    fn route_client_message(
        &mut self,
        message: &ClientJsonRpcMessage,
        http_request_id: Option<HttpRequestId>,
    ) {
        match message {
            ClientJsonRpcMessage::Request(request) => {
                if let Some(id) = http_request_id {
                    self.register_request(request, id);
                }
            }
            ClientJsonRpcMessage::Notification(notification) => {
                self.catch_cancellation_notification(notification);
            }
            _ => {}
        }
    }

    fn resolve_outbound_channel(&self, message: &ServerJsonRpcMessage) -> OutboundChannel {
        match &message {
            // SEP-2260: requests carrying an OriginatingRequestId marker ride the
            // originating request's SSE stream, never the standalone GET stream.
            ServerJsonRpcMessage::Request(json_rpc_request) => {
                use crate::model::GetExtensions;
                let originating = json_rpc_request
                    .request
                    .extensions()
                    .get::<crate::service::OriginatingRequestId>();
                match originating {
                    Some(originating) => match self
                        .resource_router
                        .get(&ResourceKey::McpRequestId(originating.0.clone()))
                    {
                        Some(id) => OutboundChannel::RequestWise {
                            id: *id,
                            close: false,
                        },
                        None => {
                            tracing::warn!(
                                originating_request_id = %originating.0,
                                "associated server request could not be routed to its \
                                 originating stream (request completed or association \
                                 lost); falling back to standalone stream"
                            );
                            OutboundChannel::Common
                        }
                    },
                    None => OutboundChannel::Common,
                }
            }
            ServerJsonRpcMessage::Notification(JsonRpcNotification {
                notification:
                    ServerNotification::ProgressNotification(Notification {
                        params: ProgressNotificationParam { progress_token, .. },
                        ..
                    }),
                ..
            }) => {
                let id = self
                    .resource_router
                    .get(&ResourceKey::ProgressToken(progress_token.clone()));

                if let Some(id) = id {
                    OutboundChannel::RequestWise {
                        id: *id,
                        close: false,
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Notification(JsonRpcNotification {
                notification:
                    ServerNotification::CancelledNotification(Notification {
                        params: CancelledNotificationParam { request_id, .. },
                        ..
                    }),
                ..
            }) => {
                if let Some(req_id) = request_id {
                    if let Some(id) = self
                        .resource_router
                        .get(&ResourceKey::McpRequestId(req_id.clone()))
                    {
                        OutboundChannel::RequestWise {
                            id: *id,
                            close: false,
                        }
                    } else {
                        OutboundChannel::Common
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Notification(_) => OutboundChannel::Common,
            ServerJsonRpcMessage::Response(json_rpc_response) => {
                if let Some(id) = self
                    .resource_router
                    .get(&ResourceKey::McpRequestId(json_rpc_response.id.clone()))
                {
                    OutboundChannel::RequestWise {
                        id: *id,
                        close: true,
                    }
                } else {
                    OutboundChannel::Common
                }
            }
            ServerJsonRpcMessage::Error(json_rpc_error) => {
                if let Some(id) = json_rpc_error.id.clone().and_then(|rid| {
                    self.resource_router
                        .get(&ResourceKey::McpRequestId(rid))
                        .copied()
                }) {
                    OutboundChannel::RequestWise { id, close: true }
                } else {
                    OutboundChannel::Common
                }
            }
        }
    }
    async fn handle_server_message(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> Result<(), SessionError> {
        let outbound_channel = self.resolve_outbound_channel(&message);
        match outbound_channel {
            OutboundChannel::RequestWise { id, close } => {
                if let Some(request_wise) = self.tx_router.get_mut(&id) {
                    request_wise.tx.send(message).await?;
                    if close {
                        self.complete_request_wise_channel(id);
                    } else {
                        // Only activity actually routed to this request can
                        // renew its deadline, never unrelated GETs or work.
                        self.refresh_active_deadline(id);
                    }
                } else {
                    return Err(SessionError::ChannelClosed(Some(id)));
                }
            }
            OutboundChannel::Common => {
                self.common.send(message).await?;
                if !self.common.has_receiver() {
                    self.shadow_txs.clear();
                }
            }
        }
        Ok(())
    }
    async fn resume(
        &mut self,
        last_event_id: EventId,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        self.evict_expired_channels();

        match last_event_id.http_request_id {
            Some(id) => {
                let request_wise = self
                    .tx_router
                    .get_mut(&id)
                    .ok_or(SessionError::ChannelClosed(Some(id)))?;
                let offset = request_wise.tx.replay_offset(last_event_id.index)?;
                let (tx, rx) = tokio::sync::mpsc::channel(self.session_config.channel_capacity);
                request_wise.tx.replay_into(&tx, offset)?;
                // A rejected cursor must not replace the live sender. A
                // completed request is replay-only and returns EOF after replay.
                if request_wise.completed_at.is_none() {
                    request_wise.tx.tx = Some(tx.clone());
                    if request_wise.unbound_watch.is_some() {
                        self.watch_unbound_receiver(id, tx);
                    }
                }
                Ok(StreamableHttpMessageReceiver {
                    http_request_id: Some(id),
                    inner: rx,
                    common_prelude: None,
                })
            }
            None => {
                self.resume_or_shadow_common(Some(last_event_id.index), None)
                    .await
            }
        }
    }

    async fn establish_common_channel(
        &mut self,
        retry: Option<Duration>,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        self.resume_or_shadow_common(None, retry).await
    }

    /// Keep one primary common stream and bounded, idle secondary connections.
    /// Close the shadows when the primary dies so they can reconnect.
    async fn resume_or_shadow_common(
        &mut self,
        cursor: Option<usize>,
        retry: Option<Duration>,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        // Check even if this connection would be a shadow.
        let offset = cursor.map(|id| self.common.replay_offset(id)).transpose()?;
        let (rx, common_prelude) = if self.common.has_receiver() {
            self.shadow_txs.retain(|tx| !tx.is_closed());
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            const MAX_SHADOW_STREAMS: usize = 32;
            if self.shadow_txs.len() >= MAX_SHADOW_STREAMS {
                self.shadow_txs.remove(0);
            }
            self.shadow_txs.push(tx);
            let priming = retry.map(ServerSseMessage::retry);
            (
                rx,
                Some(CommonPrelude {
                    priming,
                    persisted_replay: None,
                }),
            )
        } else {
            self.shadow_txs.clear();
            let (tx, rx) = tokio::sync::mpsc::channel(self.session_config.channel_capacity);
            let (priming, persisted_replay) = if self.event_store.is_some() {
                self.common.ensure_common_anchor().await?;
                let anchor = self
                    .common
                    .common_anchor
                    .as_ref()
                    .expect("persisted anchor");
                let priming = retry.map(|retry| ServerSseMessage::priming(anchor.clone(), retry));
                let replay = self
                    .common
                    .last_stored_id
                    .clone()
                    .map(|through| (anchor.clone(), through));
                (priming, replay)
            } else {
                self.common.replay_into(&tx, offset.unwrap_or_default())?;
                let priming = retry.map(|retry| {
                    if self.common.front_index() <= 1 {
                        ServerSseMessage::priming("0", retry)
                    } else {
                        // An initial client can receive the retained window
                        // but must not be given a cursor promising an older prefix.
                        ServerSseMessage::retry(retry)
                    }
                });
                (priming, None)
            };
            self.common.tx = Some(tx);
            (
                rx,
                Some(CommonPrelude {
                    priming,
                    persisted_replay,
                }),
            )
        };
        Ok(StreamableHttpMessageReceiver {
            http_request_id: None,
            inner: rx,
            common_prelude,
        })
    }

    async fn close_sse_stream(
        &mut self,
        http_request_id: Option<HttpRequestId>,
        retry_interval: Option<Duration>,
    ) -> Result<(), SessionError> {
        match http_request_id {
            // Close a request-wise stream
            Some(id) => {
                let request_wise = self
                    .tx_router
                    .get_mut(&id)
                    .filter(|rw| rw.completed_at.is_none())
                    .ok_or(SessionError::ChannelClosed(Some(id)))?;

                // Send priming event if retry interval is specified
                if let Some(interval) = retry_interval {
                    request_wise.tx.send_priming(interval).await?;
                }

                // An unbound allocation has no in-flight request to resume.
                if request_wise.unbound_watch.is_some() {
                    self.remove_request_wise_channel(id);
                } else {
                    request_wise.tx.tx = None;
                }

                tracing::debug!(
                    http_request_id = id,
                    "closed SSE stream for server-initiated disconnection"
                );
                Ok(())
            }
            // Close the standalone (common) stream
            None => {
                // Send priming event if retry interval is specified
                if let Some(interval) = retry_interval {
                    self.common.send_priming(interval).await?;
                }

                self.common.tx = None;

                // Also close all shadow streams
                self.shadow_txs.clear();

                tracing::debug!("closed standalone SSE stream for server-initiated disconnection");
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum SessionEvent {
    ClientMessage {
        message: ClientJsonRpcMessage,
        http_request_id: Option<HttpRequestId>,
    },
    EstablishRequestWiseChannel {
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    EstablishRequestStream {
        message: ClientJsonRpcMessage,
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    CloseRequestWiseChannel {
        id: HttpRequestId,
        responder: oneshot::Sender<Result<(), SessionError>>,
    },
    Resume {
        last_event_id: EventId,
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    InitializeRequest {
        request: ClientJsonRpcMessage,
        responder: oneshot::Sender<Result<ServerJsonRpcMessage, SessionError>>,
    },
    Close,
    CloseSseStream {
        /// The HTTP request ID to close. If `None`, closes the standalone (common) stream.
        http_request_id: Option<HttpRequestId>,
        /// Optional retry interval. If provided, a priming event is sent before closing.
        retry_interval: Option<Duration>,
        responder: oneshot::Sender<Result<(), SessionError>>,
    },
    EstablishCommonChannel {
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
    EstablishCommonChannelWithRetry {
        retry: Option<Duration>,
        responder: oneshot::Sender<Result<StreamableHttpMessageReceiver, SessionError>>,
    },
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SessionQuitReason {
    ServiceTerminated,
    ClientTerminated,
    ExpectInitializeRequest,
    ExpectInitializeResponse,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct LocalSessionHandle {
    id: SessionId,
    // after all event_tx drop, inner task will be terminated
    event_tx: Sender<SessionEvent>,
    lifetime: CancellationToken,
}

impl LocalSessionHandle {
    /// Get the session id
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Close the session
    pub async fn close(&self) -> Result<(), SessionError> {
        self.event_tx
            .send(SessionEvent::Close)
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        Ok(())
    }

    /// Send a message to the session
    pub async fn push_message(
        &self,
        message: ClientJsonRpcMessage,
        http_request_id: Option<HttpRequestId>,
    ) -> Result<(), SessionError> {
        self.event_tx
            .send(SessionEvent::ClientMessage {
                message,
                http_request_id,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        Ok(())
    }

    /// establish a channel for a http-request, the corresponded message from server will be
    /// sent through this channel. The channel will be closed when the request is completed,
    /// or you can close it manually by calling [`LocalSessionHandle::close_request_wise_channel`].
    pub async fn establish_request_wise_channel(
        &self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishRequestWiseChannel { responder: tx })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    async fn establish_request_stream(
        &self,
        message: ClientJsonRpcMessage,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (responder, reply) = oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishRequestStream { message, responder })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        reply
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Close the request-wise channel and discard its in-memory routing and replay state.
    /// Use [`Self::close_sse_stream`] to disconnect a live SSE stream without
    /// discarding the in-flight request or its replay state.
    pub async fn close_request_wise_channel(
        &self,
        request_id: HttpRequestId,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseRequestWiseChannel {
                id: request_id,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Establish a common channel for general purpose messages.
    pub async fn establish_common_channel(
        &self,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishCommonChannel { responder: tx })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    async fn establish_common_channel_with_retry(
        &self,
        retry: Option<Duration>,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (responder, reply) = oneshot::channel();
        self.event_tx
            .send(SessionEvent::EstablishCommonChannelWithRetry { retry, responder })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        reply
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Resume streaming response strictly after the last local event ID, for request-wise
    /// and common channels. With an external EventStore, use [`SessionManager::resume`]
    /// instead to resolve the store's opaque cursor.
    pub async fn resume(
        &self,
        last_event_id: EventId,
    ) -> Result<StreamableHttpMessageReceiver, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::Resume {
                last_event_id,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Send an initialize request to the session. And wait for the initialized response.
    ///
    /// This is used to establish a session with the server.
    pub async fn initialize(
        &self,
        request: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::InitializeRequest {
                request,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Close an SSE stream for a specific request.
    ///
    /// This closes the SSE connection for a POST request stream, but keeps the session
    /// and message cache active. Clients can reconnect using the `Last-Event-ID` header
    /// via a GET request to resume receiving messages.
    ///
    /// # Arguments
    ///
    /// * `http_request_id` - The HTTP request ID of the stream to close
    /// * `retry_interval` - Optional retry interval. If provided, a priming event is sent
    pub async fn close_sse_stream(
        &self,
        http_request_id: HttpRequestId,
        retry_interval: Option<Duration>,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseSseStream {
                http_request_id: Some(http_request_id),
                retry_interval,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }

    /// Close the standalone SSE stream.
    ///
    /// This closes the standalone SSE connection (established via GET request),
    /// but keeps the session and message cache active. Clients can reconnect using
    /// the `Last-Event-ID` header via a GET request to resume receiving messages.
    ///
    /// # Arguments
    ///
    /// * `retry_interval` - Optional retry interval. If provided, a priming event is sent
    pub async fn close_standalone_sse_stream(
        &self,
        retry_interval: Option<Duration>,
    ) -> Result<(), SessionError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.event_tx
            .send(SessionEvent::CloseSseStream {
                http_request_id: None,
                retry_interval,
                responder: tx,
            })
            .await
            .map_err(|_| SessionError::SessionServiceTerminated)?;
        rx.await
            .map_err(|_| SessionError::SessionServiceTerminated)?
    }
}

pub type SessionTransport = WorkerTransport<LocalSessionWorker>;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LocalSessionWorkerError {
    #[error("transport terminated")]
    TransportTerminated,
    #[error("unexpected message: {0:?}")]
    UnexpectedEvent(SessionEvent),
    #[error("fail to send initialize request {0}")]
    FailToSendInitializeRequest(SessionError),
    #[error("fail to handle message: {0}")]
    FailToHandleMessage(SessionError),
    #[error("init timeout after {}ms", _0.as_millis())]
    InitTimeout(Duration),
    #[error("Transport closed")]
    TransportClosed,
    #[error("Tokio join error {0}")]
    TokioJoinError(#[from] tokio::task::JoinError),
}
impl Worker for LocalSessionWorker {
    type Error = LocalSessionWorkerError;
    type Role = RoleServer;
    fn err_closed() -> Self::Error {
        LocalSessionWorkerError::TransportClosed
    }
    fn err_join(e: tokio::task::JoinError) -> Self::Error {
        LocalSessionWorkerError::TokioJoinError(e)
    }
    fn config(&self) -> crate::transport::worker::WorkerConfig {
        crate::transport::worker::WorkerConfig {
            name: Some(format!("streamable-http-session-{}", self.id)),
            channel_buffer_capacity: self.session_config.channel_capacity,
        }
    }
    #[instrument(name = "streamable_http_session", skip_all, fields(id = self.id.as_ref()))]
    async fn run(
        self,
        context: WorkerContext<Self>,
    ) -> Result<(), WorkerQuitReason<Self::Error>> {
        let ct = context.cancellation_token.clone();
        tokio::select! {
            biased;
            _ = ct.cancelled() => Err(WorkerQuitReason::Cancelled),
            result = self.run_session(context) => result,
        }
    }
}

impl LocalSessionWorker {
    async fn run_session(
        mut self,
        mut context: WorkerContext<Self>,
    ) -> Result<(), WorkerQuitReason<LocalSessionWorkerError>> {
        enum InnerEvent {
            FromHttpService(SessionEvent),
            FromHandler(WorkerSendRequest<LocalSessionWorker>),
        }
        let init_timeout = self.session_config.init_timeout.unwrap_or(Duration::MAX);
        let evt = tokio::select! {
            evt = self.event_rx.recv() => evt.ok_or_else(|| {
                WorkerQuitReason::fatal(
                    LocalSessionWorkerError::TransportTerminated,
                    "get initialize request",
                )
            })?,
            _ = tokio::time::sleep(init_timeout) => {
                return Err(WorkerQuitReason::fatal(
                    LocalSessionWorkerError::InitTimeout(init_timeout),
                    "waiting for initialize request",
                ));
            }
        };
        let SessionEvent::InitializeRequest { request, responder } = evt else {
            return Err(WorkerQuitReason::fatal(
                LocalSessionWorkerError::UnexpectedEvent(evt),
                "get initialize request",
            ));
        };
        context.send_to_handler(request).await?;
        let send_initialize_response = context.recv_from_handler().await?;
        responder
            .send(Ok(send_initialize_response.message))
            .map_err(|_| {
                WorkerQuitReason::fatal(
                    LocalSessionWorkerError::FailToSendInitializeRequest(
                        SessionError::SessionServiceTerminated,
                    ),
                    "send initialize response",
                )
            })?;
        send_initialize_response
            .responder
            .send(Ok(()))
            .map_err(|_| WorkerQuitReason::HandlerTerminated)?;
        let mut last_activity = Instant::now();
        loop {
            self.evict_expired_channels();
            if let Some(request_id) = self.expire_active_request() {
                if let Some(request_id) = request_id {
                    context
                        .send_to_handler(ClientJsonRpcMessage::notification(
                            ClientNotification::CancelledNotification(CancelledNotification::new(
                                CancelledNotificationParam::new(
                                    Some(request_id),
                                    Some("request stream inactivity timeout".into()),
                                ),
                            )),
                        ))
                        .await?;
                }
                if self.resource_router.is_empty() {
                    last_activity = Instant::now();
                }
                continue;
            }

            // Only bound, unfinished requests have routes. Neither a bare SSE
            // allocation nor a completed replay cache entry keeps a session busy.
            let has_active_work = !self.resource_router.is_empty();
            let idle_timeout = if has_active_work {
                None
            } else {
                self.session_config.keep_alive
            };
            let idle_deadline = idle_timeout.and_then(|d| last_activity.checked_add(d));
            let next_maintenance = [
                self.completed_deadlines.front().map(|&(at, _)| at),
                self.active_deadlines.first().map(|&(at, _)| at),
            ]
            .into_iter()
            .flatten()
            .min();
            let event = tokio::select! {
                event = self.event_rx.recv() => {
                    if let Some(event) = event {
                        InnerEvent::FromHttpService(event)
                    } else {
                        return Err(WorkerQuitReason::fatal(LocalSessionWorkerError::TransportTerminated, "waiting next session event"))
                    }
                },
                from_handler = context.recv_from_handler() => {
                    InnerEvent::FromHandler(from_handler?)
                }
                _ = async {
                    if let Some(tx) = &self.common.tx {
                        tx.closed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.common.tx = None;
                    self.shadow_txs.clear();
                    continue;
                }
                abandoned = self.unbound_watches.next(), if !self.unbound_watches.is_empty() => {
                    if let Some(Some(id)) = abandoned {
                        self.remove_request_wise_channel(id);
                    }
                    continue;
                }
                _ = async {
                    match idle_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    return Err(WorkerQuitReason::IdleTimeout(
                        idle_timeout.unwrap_or(Duration::MAX),
                    ))
                }
                _ = async {
                    match next_maintenance {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    continue;
                }
            };
            last_activity = Instant::now();
            match event {
                InnerEvent::FromHandler(WorkerSendRequest {
                    message, responder, ..
                }) => {
                    // catch response
                    let to_unregister = match &message {
                        crate::model::JsonRpcMessage::Response(json_rpc_response) => {
                            let request_id = json_rpc_response.id.clone();
                            Some(ResourceKey::McpRequestId(request_id))
                        }
                        crate::model::JsonRpcMessage::Error(json_rpc_error) => {
                            json_rpc_error.id.clone().map(ResourceKey::McpRequestId)
                        }
                        _ => {
                            None
                            // no need to unregister resource
                        }
                    };
                    let handle_result = self
                        .handle_server_message(message)
                        .await
                        .map_err(LocalSessionWorkerError::FailToHandleMessage);
                    let _ = responder.send(handle_result).inspect_err(|error| {
                        tracing::warn!(?error, "failed to send message to http service handler");
                    });
                    if let Some(to_unregister) = to_unregister {
                        self.unregister_resource(&to_unregister);
                    }
                }
                InnerEvent::FromHttpService(SessionEvent::ClientMessage {
                    message: json_rpc_message,
                    http_request_id,
                }) => {
                    self.route_client_message(&json_rpc_message, http_request_id);
                    context.send_to_handler(json_rpc_message).await?;
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishRequestWiseChannel {
                    responder,
                }) => {
                    self.handoff_request_wise_channel(responder).await;
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishRequestStream {
                    message,
                    responder,
                }) => {
                    // Commit allocation and dispatch in the same worker turn.
                    // A dropped handoff cannot strand an unbound channel.
                    if let Some(id) = self.handoff_request_wise_channel(responder).await {
                        self.route_client_message(&message, Some(id));
                        context.send_to_handler(message).await?;
                    }
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishCommonChannel { responder }) => {
                    let handle_result = self.establish_common_channel(None).await;
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::EstablishCommonChannelWithRetry {
                    retry,
                    responder,
                }) => {
                    let handle_result = self.establish_common_channel(retry).await;
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::CloseRequestWiseChannel {
                    id,
                    responder,
                }) => {
                    self.remove_request_wise_channel(id);
                    let _ = responder.send(Ok(()));
                }
                InnerEvent::FromHttpService(SessionEvent::Resume {
                    last_event_id,
                    responder,
                }) => {
                    let handle_result = self.resume(last_event_id).await;
                    let _ = responder.send(handle_result);
                }
                InnerEvent::FromHttpService(SessionEvent::Close) => {
                    return Err(WorkerQuitReason::TransportClosed);
                }
                InnerEvent::FromHttpService(SessionEvent::CloseSseStream {
                    http_request_id,
                    retry_interval,
                    responder,
                }) => {
                    let handle_result =
                        self.close_sse_stream(http_request_id, retry_interval).await;
                    let _ = responder.send(handle_result);
                }
                _ => {
                    // ignore
                }
            }
            if has_active_work && self.resource_router.is_empty() {
                // Start a fresh idle period once the last bound request is done.
                last_activity = Instant::now();
            }
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionConfig {
    /// the capacity of the channel for the session. Default is 16.
    pub channel_capacity: usize,
    /// The session will be closed after this duration of inactivity.
    ///
    /// This serves as a safety net for cleaning up sessions whose HTTP
    /// connections have silently dropped (e.g., due to an HTTP/2
    /// `RST_STREAM`). Without a timeout, such sessions become zombies:
    /// the session worker keeps running indefinitely because the session
    /// handle's sender is still held in the session manager, preventing
    /// the worker's event channel from closing.
    ///
    /// Defaults to 5 minutes. Set to `None` to disable (not recommended
    /// for long-running servers behind proxies).
    pub keep_alive: Option<Duration>,
    /// Inactivity limit for each bound, unfinished request.
    ///
    /// It starts when the request is bound, and activity routed to that
    /// request renews it. On expiry only that request is cancelled; already
    /// committed events remain eligible for replay. It never shortens
    /// [`Self::keep_alive`], and has no effect when idle expiry is disabled.
    /// Defaults to 30 minutes.
    pub active_request_keep_alive: Duration,
    /// SSE retry interval for priming events on request-wise streams and
    /// common streams opened directly through the session manager.
    /// When set, the session layer prepends a priming event with the correct
    /// stream-identifying event ID to each request-wise SSE stream.
    /// Default is 3 seconds, matching `StreamableHttpServerConfig::default()`.
    pub sse_retry: Option<Duration>,
    /// How long to retain completed request-wise channel caches for late
    /// resume requests when not using an EventStore. After this duration, completed entries are evicted
    /// and resume will return an error. Default is 60 seconds.
    pub completed_cache_ttl: Duration,
    /// Maximum duration to wait for the `initialize` request after session
    /// creation. If not received within this window, the session is
    /// terminated. Default is 60 seconds. Set to `None` to disable.
    pub init_timeout: Option<Duration>,
}

impl SessionConfig {
    pub const DEFAULT_CHANNEL_CAPACITY: usize = 16;
    pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(300);
    pub const DEFAULT_ACTIVE_REQUEST_KEEP_ALIVE: Duration = Duration::from_secs(30 * 60);
    pub const DEFAULT_SSE_RETRY: Duration = Duration::from_secs(3);
    pub const DEFAULT_COMPLETED_CACHE_TTL: Duration = Duration::from_secs(60);
    pub const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(60);
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            channel_capacity: Self::DEFAULT_CHANNEL_CAPACITY,
            keep_alive: Some(Self::DEFAULT_KEEP_ALIVE),
            active_request_keep_alive: Self::DEFAULT_ACTIVE_REQUEST_KEEP_ALIVE,
            sse_retry: Some(Self::DEFAULT_SSE_RETRY),
            completed_cache_ttl: Self::DEFAULT_COMPLETED_CACHE_TTL,
            init_timeout: Some(Self::DEFAULT_INIT_TIMEOUT),
        }
    }
}

/// Create a new session with the given id and configuration.
///
/// This function will return a pair of [`LocalSessionHandle`] and [`LocalSessionWorker`].
///
/// You can run the [`LocalSessionWorker`] as a transport for mcp server. And use the [`LocalSessionHandle`] operate the session.
pub fn create_local_session(
    id: impl Into<SessionId>,
    config: SessionConfig,
) -> (LocalSessionHandle, LocalSessionWorker) {
    create_local_session_with_event_store(id, config, None)
}

fn create_local_session_with_event_store(
    id: impl Into<SessionId>,
    config: SessionConfig,
    event_store: Option<Arc<dyn EventStore>>,
) -> (LocalSessionHandle, LocalSessionWorker) {
    let id = id.into();
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(config.channel_capacity);
    let common = CachedTx::new_common(config.channel_capacity, &id, event_store.clone());
    tracing::info!(session_id = ?id, "create new session");
    let lifetime = CancellationToken::new();
    let handle = LocalSessionHandle {
        event_tx,
        lifetime: lifetime.clone(),
        id: id.clone(),
    };
    let session_worker = LocalSessionWorker {
        next_http_request_id: 0,
        id,
        tx_router: HashMap::new(),
        resource_router: HashMap::new(),
        completed_deadlines: VecDeque::new(),
        active_deadlines: BTreeSet::new(),
        unbound_watches: FuturesUnordered::new(),
        common,
        shadow_txs: Vec::new(),
        event_rx,
        _lifetime_guard: lifetime.drop_guard(),
        session_config: config.clone(),
        event_store,
    };
    (handle, session_worker)
}
