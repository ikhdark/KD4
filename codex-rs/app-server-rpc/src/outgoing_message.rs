use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use codex_analytics::AnalyticsEventsClient;
use codex_analytics::TurnDeliveryFact;
use codex_analytics::TurnDeliveryStatus;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::McpServerElicitationRequest;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_otel::span_w3c_trace_context;
use codex_protocol::ThreadId;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument;
use tracing::Span;
use tracing::warn;

use crate::error_code::internal_error;
use crate::server_request_error::TURN_TRANSITION_PENDING_REQUEST_ERROR_REASON;
pub use codex_app_server_transport::ConnectionId;
pub use codex_app_server_transport::OutgoingError;
pub use codex_app_server_transport::OutgoingMessage;
pub use codex_app_server_transport::OutgoingResponse;
pub use codex_app_server_transport::QueuedOutgoingMessage;


pub type ClientRequestResult = std::result::Result<Result, JSONRPCErrorError>;

const TURN_DELIVERY_RECEIPT_TIMEOUT: Duration = Duration::from_secs(30);
pub const RESOURCE_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Reserve output capacity before locking mutable state. Sending a freshly
/// captured notification through this permit is synchronous, so publication
/// cannot race a later state transition while waiting for backpressure.
pub struct ServerNotificationPermit {
    permit: mpsc::OwnedPermit<OutgoingEnvelope>,
    deadline: tokio::time::Instant,
    targets: Vec<(ConnectionId, DeliveryRoute)>,
    shutdown: CancellationToken,
}

impl ServerNotificationPermit {
    pub fn send(self, notification: ServerNotification) {
        tracing::trace!("app-server event: {notification}");
        if self.shutdown.is_cancelled() {
            return;
        }
        if tokio::time::Instant::now() >= self.deadline {
            for (_, route) in self.targets {
                route.fail();
            }
            warn!("server notification permit expired before publication");
            return;
        }
        self.permit.send(OutgoingEnvelope::Broadcast {
            message: OutgoingMessage::AppServerNotification(notification),
        });
    }
}
/// Terminal broadcast queue admission, not transport or peer receipt.
#[must_use = "handle terminal broadcast failure before a route snapshot was captured"]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalBroadcastOutcome {
    Enqueued,
    /// The deadline or lane prevented admission; the captured routes were retired.
    FailedWithRouteSnapshot,
    /// No route-generation snapshot was obtained; no routes were retired.
    FailedBeforeRouteSnapshot,
    Shutdown,
}

const NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR: &str =
    "client request canceled because no active authorized connections are available";
const NO_INITIALIZED_CONNECTIONS_ERROR: &str =
    "client request canceled because no initialized connections are available";
const ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR: &str =
    "client request canceled because all authorized connections disconnected";
const ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR: &str =
    "client request canceled because delivery failed for all authorized connections";
/// The request owner could not deliver or lost all eligible connections.
pub fn client_request_unavailable(error: &JSONRPCErrorError) -> bool {
    error.code == crate::error_code::INTERNAL_ERROR_CODE
        && matches!(
            error.message.as_str(),
            NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR
                | NO_INITIALIZED_CONNECTIONS_ERROR
                | ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR
                | ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR
        )
}

/// Stable identifier for a client request scoped to a transport connection.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ConnectionRequestId {
    pub connection_id: ConnectionId,
    pub request_id: RequestId,
}

/// Trace data we keep for an incoming request until we send its final
/// response or error.
#[derive(Clone)]
pub struct RequestContext {
    request_id: ConnectionRequestId,
    generation: Arc<()>,
    span: Span,
    parent_trace: Option<W3cTraceContext>,
    work_lease: Option<Arc<RequestWorkLease>>,
    delivery_route: Option<DeliveryRoute>,
    mobile_observation_id: Option<String>,
    received: std::time::Instant,
}

/// A request answered slower than this is logged with its outcome. Refusals
/// are logged at any latency: a client only shows them as a failure, and the
/// log otherwise holds nothing about a request after its receipt.
const SLOW_REQUEST: std::time::Duration = std::time::Duration::from_secs(1);

impl RequestContext {
    pub fn new(
        request_id: ConnectionRequestId,
        span: Span,
        parent_trace: Option<W3cTraceContext>,
    ) -> Self {
        Self {
            request_id,
            generation: Arc::new(()),
            span,
            parent_trace,
            work_lease: None,
            delivery_route: None,
            mobile_observation_id: None,
            received: std::time::Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.received.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Capture-only identity; never participates in request admission or replay.
    pub fn set_mobile_observation_id(&mut self, id: Option<String>) {
        self.mobile_observation_id = id;
    }

    pub fn mobile_observation_id(&self) -> Option<&str> {
        self.mobile_observation_id.as_deref()
    }

    /// Counts the incoming carrier retained with this request, without cloning it.
    /// Outgoing span carriers can differ from the original admission payload.
    pub fn retained_trace_bytes_up_to(&self, max_bytes: usize) -> usize {
        self.parent_trace.as_ref().map_or(0, |trace| {
            codex_app_server_transport::serialized_request_bytes_up_to(trace, max_bytes)
        })
    }

    pub fn request_trace(&self) -> Option<W3cTraceContext> {
        span_w3c_trace_context(&self.span).or_else(|| self.parent_trace.clone())
    }

    pub fn span(&self) -> Span {
        self.span.clone()
    }

    pub fn request_id(&self) -> &ConnectionRequestId {
        &self.request_id
    }

    fn record_turn_id(&self, turn_id: &str) {
        self.span.record("turn.id", turn_id);
    }
}

#[derive(Debug)]
pub struct OutgoingWriteReceipt {
    /// Transport delivery boundary, not client receipt. Remote control normally
    /// reports a local flush, with relay acknowledgment as a fallback if the
    /// socket writer exits before settling an acknowledged frame.
    pub writer: oneshot::Sender<Instant>,
    pub filtered: Option<oneshot::Sender<()>>,
}

impl From<oneshot::Sender<Instant>> for OutgoingWriteReceipt {
    fn from(writer: oneshot::Sender<Instant>) -> Self {
        Self {
            writer,
            filtered: None,
        }
    }
}

/// Publication on the route that can race a response or notification on the
/// other lane. A shared FIFO needs only successful enqueue.
pub struct RoutePublicationFence {
    writer: Option<oneshot::Receiver<Instant>>,
    filtered: Option<oneshot::Receiver<()>>,
}

impl RoutePublicationFence {
    /// The operation owner bounds this wait and decides how to fail its route.
    pub async fn wait(self) -> bool {
        let Some(mut writer) = self.writer else {
            return true;
        };
        if let Some(filtered) = self.filtered {
            tokio::select! {
                biased;
                result = filtered => {
                    if result.is_ok() {
                        return true;
                    }
                    // The normal forwarding path drops the filter sender.
                }
                result = &mut writer => return result.is_ok(),
            }
        }
        writer.await.is_ok()
    }
}

#[derive(Debug)]
pub enum OutgoingEnvelope {
    ToConnection {
        connection_id: ConnectionId,
        message: OutgoingMessage,
        write_complete_tx: Option<OutgoingWriteReceipt>,
    },
    Broadcast {
        message: OutgoingMessage,
    },
}

// Shared by the handler and final-response context, including deferred replies.
struct RequestWorkLease {
    _global: tokio::sync::OwnedSemaphorePermit,
    _connection: tokio::sync::OwnedSemaphorePermit,
    _global_bytes: tokio::sync::OwnedSemaphorePermit,
    _connection_bytes: tokio::sync::OwnedSemaphorePermit,
}

/// Sends messages to the client and manages request callbacks.
pub struct OutgoingMessageSender {
    outstanding: Arc<tokio::sync::Semaphore>,
    outstanding_control: Arc<tokio::sync::Semaphore>,
    outstanding_bytes: Arc<tokio::sync::Semaphore>,
    next_server_request_id: AtomicI64,
    rejection_slots: Arc<tokio::sync::Semaphore>,
    sender: mpsc::Sender<OutgoingEnvelope>,
    notification_sender: Option<mpsc::Sender<OutgoingEnvelope>>,
    active_connections: Arc<Mutex<HashMap<ConnectionId, ActiveConnection>>>,
    dynamic_tool_owners: Mutex<DynamicToolOwners>,
    request_id_to_callback: Arc<StdMutex<PendingCallbackRegistry>>,
    request_publication_stopped: CancellationToken,
    /// Incoming requests that are still waiting on a final response or error.
    /// We keep them here because this is where responses, errors, and
    /// disconnect cleanup all get handled.
    request_contexts: StdMutex<HashMap<ConnectionId, HashMap<RequestId, RequestContext>>>,
    component_notification_cache: StdMutex<ComponentNotificationCache>,
    analytics_events_client: AnalyticsEventsClient,
    delivery_tasks: TaskTracker,
    delivery_shutdown: CancellationToken,
    delivery_accepting: Mutex<bool>,
}

#[derive(Default)]
struct DynamicToolOwners {
    owner_by_thread: HashMap<ThreadId, ConnectionId>,
    threads_by_owner: HashMap<ConnectionId, HashSet<ThreadId>>,
}

impl DynamicToolOwners {
    fn insert(&mut self, thread_id: ThreadId, connection_id: ConnectionId) {
        if let Some(old_owner) = self.owner_by_thread.insert(thread_id, connection_id)
            && old_owner != connection_id
        {
            remove_index_value(&mut self.threads_by_owner, &old_owner, &thread_id);
        }
        self.threads_by_owner.entry(connection_id).or_default().insert(thread_id);
    }

    fn remove(&mut self, thread_id: &ThreadId) {
        if let Some(owner) = self.owner_by_thread.remove(thread_id) {
            remove_index_value(&mut self.threads_by_owner, &owner, thread_id);
        }
    }

    fn remove_connection(&mut self, connection_id: ConnectionId) {
        if let Some(threads) = self.threads_by_owner.remove(&connection_id) {
            for thread_id in threads {
                self.owner_by_thread.remove(&thread_id);
            }
        }
    }
}

struct ActiveConnection {
    outstanding: Arc<tokio::sync::Semaphore>,
    outstanding_control: Arc<tokio::sync::Semaphore>,
    outstanding_bytes: Arc<tokio::sync::Semaphore>,
    initialized: Arc<AtomicBool>,
    supports_openai_form_elicitation: bool,
    experimental_api_enabled: bool,
    file_change_effects: bool,
    remote_control: bool,
    delivery_failure: Arc<CancellationToken>,
}

#[derive(Clone)]
struct DeliveryRoute {
    initialized: Arc<AtomicBool>,
    experimental_api_enabled: bool,
    failed: Arc<CancellationToken>,
    remote_control: bool,
}

// Only the remote wire value receives the optional compatibility fields.
fn project_remote_response(
    response: &ClientResponsePayload,
    value: &mut Result,
) -> serde_json::Result<()> {
    use codex_app_server_protocol_types::LegacySandboxPolicy;

    let (profile, cwd) = match response {
        ClientResponsePayload::ThreadStart(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::ThreadResume(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::ThreadFork(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::GetAccount(_) | ClientResponsePayload::GetAuthStatus(_) => {
            value["requiresOpenaiAuth"] = true.into();
            return Ok(());
        }
        _ => return Ok(()),
    };
    value["sandbox"] = serde_json::to_value(LegacySandboxPolicy::for_remote(profile, cwd))?;
    Ok(())
}

impl DeliveryRoute {
    // Both committed resumes and ordinary replies must project the same wire
    // shape before size checks, without changing the typed analytics payload.
    fn project_response(
        &self,
        response: ClientResponsePayload,
        id: RequestId,
    ) -> serde_json::Result<(RequestId, Result, Option<ClientResponsePayload>)> {
        let (id, mut value, payload) =
            response.into_projected_jsonrpc_parts(id, self.experimental_api_enabled)?;
        if self.remote_control && let Some(response) = &payload {
            project_remote_response(response, &mut value)?;
        }
        Ok((id, value, payload))
    }

    fn is_current(&self, connection: Option<&ActiveConnection>) -> bool {
        !self.failed.is_cancelled()
            && connection.is_some_and(|connection| {
                Arc::ptr_eq(&connection.delivery_failure, &self.failed)
            })
    }

    fn fail(&self) {
        self.initialized.store(false, Ordering::Release);
        self.failed.cancel();
    }
}

impl ActiveConnection {
    fn delivery_route(&self) -> DeliveryRoute {
        DeliveryRoute {
            initialized: Arc::clone(&self.initialized),
            experimental_api_enabled: self.experimental_api_enabled,
            failed: Arc::clone(&self.delivery_failure),
            remote_control: self.remote_control,
        }
    }
}

/// Settled whole-file bodies carried by a completed file change, when present.
fn completed_file_change_effects(
    notification: &mut ServerNotification,
) -> Option<&mut Option<codex_protocol::items::FileChangeEffects>> {
    match notification {
        ServerNotification::ItemCompleted(completed) => match &mut completed.item {
            codex_app_server_protocol_types::ThreadItem::FileChange { effects, .. }
                if effects.is_some() =>
            {
                Some(effects)
            }
            _ => None,
        },
        _ => None,
    }
}

impl ActiveConnection {
    fn accepts_request(&self, request: &ServerRequest) -> bool {
        if !self.initialized.load(Ordering::Acquire) {
            return false;
        }
        match request {
            ServerRequest::McpServerElicitationRequest { params, .. }
                if matches!(&params.request, McpServerElicitationRequest::OpenAiForm { .. }) =>
            {
                self.supports_openai_form_elicitation
            }
            _ => true,
        }
    }
}

#[derive(Clone)]
pub struct ThreadScopedOutgoingMessageSender {
    outgoing: Arc<OutgoingMessageSender>,
    connection_ids: Arc<Vec<ConnectionId>>,
    experimental_api_connection_ids: Arc<Vec<ConnectionId>>,
    thread_id: ThreadId,
}

struct ResponseEnqueueCutoff {
    deadline: tokio::time::Instant,
    context: Option<RequestContext>,
    route: Option<DeliveryRoute>,
}

struct ResponseEnqueueDeadlineExpired;

/// A dropped terminal send cannot leave its exact incoming request claimed.
/// The captured route token belongs to this connection generation only.
struct TerminalRequestDelivery<'a> {
    outgoing: &'a OutgoingMessageSender,
    context: Option<&'a RequestContext>,
    route: &'a DeliveryRoute,
}

impl TerminalRequestDelivery<'_> {
    fn finish(mut self) {
        self.outgoing.finish_request_context(self.context.take());
    }

    fn transfer(mut self) {
        self.context = None;
    }
}

impl Drop for TerminalRequestDelivery<'_> {
    fn drop(&mut self) {
        if let Some(context) = self.context.take() {
            self.outgoing.remove_request_context(context, || self.route.fail());
        }
    }
}

fn remove_index_value<K: Eq + std::hash::Hash, V: Eq + std::hash::Hash>(
    index: &mut HashMap<K, HashSet<V>>,
    key: &K,
    value: &V,
) {
    if let Some(values) = index.get_mut(key) {
        values.remove(value);
        if values.is_empty() {
            index.remove(key);
        }
    }
}

#[derive(Default)]
struct ComponentNotificationCache {
    entries: HashMap<ConnectionId, HashMap<ComponentNotificationKey, ComponentNotificationEntry>>,
    connections_by_thread: HashMap<String, HashSet<ConnectionId>>,
}

#[derive(Default)]
struct ComponentNotificationEntry {
    committed: Option<Arc<ServerNotification>>,
    pending: Option<ComponentNotificationPublication>,
}

struct ComponentNotificationPublication {
    // Replacing or discarding the pending entry wakes its capacity waiter.
    _retire: tokio_util::sync::DropGuard,
    identity: Arc<()>,
    notification: Arc<ServerNotification>,
}

struct ComponentNotificationOwner<'a> {
    cache: &'a StdMutex<ComponentNotificationCache>,
    connection_id: ConnectionId,
    key_and_identity: Option<(ComponentNotificationKey, Arc<()>)>,
    generation: CancellationToken,
}

impl Drop for ComponentNotificationOwner<'_> {
    fn drop(&mut self) {
        let Some((key, identity)) = &self.key_and_identity else { return };
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_pending(self.connection_id, key, identity);
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum ComponentNotificationKey {
    TokenUsage(String),
    RateLimits(String),
}

impl ComponentNotificationKey {
    fn new(notification: &ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                Some(Self::TokenUsage(notification.thread_id.clone()))
            }
            ServerNotification::AccountRateLimitsUpdated(notification) => {
                let family = notification.rate_limits.limit_id.as_deref().map(str::trim)
                    .filter(|id| !id.is_empty()).unwrap_or("codex")
                    .to_ascii_lowercase().replace('-', "_");
                Some(Self::RateLimits(family))
            }
            _ => None,
        }
    }
}

fn component_values_equal(left: &ServerNotification, right: &ServerNotification) -> bool {
    match (left, right) {
        (ServerNotification::ThreadTokenUsageUpdated(left), ServerNotification::ThreadTokenUsageUpdated(right)) => left == right,
        (ServerNotification::AccountRateLimitsUpdated(left), ServerNotification::AccountRateLimitsUpdated(right)) => left.rate_limits == right.rate_limits,
        _ => false,
    }
}

impl ComponentNotificationCache {
    fn begin_publication<'a>(
        &mut self,
        cache: &'a StdMutex<Self>,
        connection_id: ConnectionId,
        notification: &ServerNotification,
        force: bool,
        snapshot: &mut Option<Arc<ServerNotification>>,
    ) -> Option<ComponentNotificationOwner<'a>> {
        let generation = CancellationToken::new();
        let Some(key) = ComponentNotificationKey::new(notification) else {
            return Some(ComponentNotificationOwner {
                cache,
                connection_id,
                key_and_identity: None,
                generation,
            });
        };
        let entry = self.entries.entry(connection_id).or_default().entry(key.clone()).or_default();
        if !force {
            if entry.pending.as_ref().is_some_and(|pending| {
                component_values_equal(&pending.notification, notification)
            }) {
                // Preserve the existing waiting owner and deadline, including a forced
                // snapshot that the attaching peer's lifecycle is still awaiting.
                return None;
            }
            if entry.committed.as_ref().is_some_and(|committed| {
                component_values_equal(committed, notification)
            }) {
                // A return to the committed value supersedes any pending distinct value.
                entry.pending.take();
                return None;
            }
        }
        let identity = Arc::new(());
        let notification = snapshot.get_or_insert_with(|| Arc::new(notification.clone()));
        entry.pending = Some(ComponentNotificationPublication {
            _retire: generation.clone().drop_guard(),
            identity: Arc::clone(&identity),
            notification: Arc::clone(notification),
        });
        if let ComponentNotificationKey::TokenUsage(thread_id) = &key {
            self.connections_by_thread.entry(thread_id.clone()).or_default().insert(connection_id);
        }
        Some(ComponentNotificationOwner {
            cache,
            connection_id,
            key_and_identity: Some((key, identity)),
            generation,
        })
    }

    fn record_publication(&mut self, owner: &ComponentNotificationOwner<'_>) {
        if let Some((key, _)) = &owner.key_and_identity
            && let Some(entry) = self.entries.get_mut(&owner.connection_id).and_then(|entries| entries.get_mut(key))
            && let Some(published) = entry.pending.take()
        {
            entry.committed = Some(published.notification);
        }
    }

    fn remove_pending(
        &mut self,
        connection_id: ConnectionId,
        key: &ComponentNotificationKey,
        identity: &Arc<()>,
    ) {
        if let Some(entries) = self.entries.get_mut(&connection_id)
            && let Some(entry) = entries.get_mut(key)
            && entry.pending.as_ref().is_some_and(|pending| {
                Arc::ptr_eq(&pending.identity, identity)
            })
        {
            entry.pending.take();
            if entry.committed.is_none() {
                entries.remove(key);
                if entries.is_empty() {
                    self.entries.remove(&connection_id);
                }
                if let ComponentNotificationKey::TokenUsage(thread_id) = key {
                    remove_index_value(&mut self.connections_by_thread, thread_id, &connection_id);
                }
            }
        }
    }

    fn remove_connection(&mut self, connection_id: ConnectionId) {
        if let Some(entries) = self.entries.remove(&connection_id) {
            for key in entries.into_keys() {
                if let ComponentNotificationKey::TokenUsage(thread_id) = key {
                    remove_index_value(&mut self.connections_by_thread, &thread_id, &connection_id);
                }
            }
        }
    }

    fn remove_thread(&mut self, thread_id: &str) {
        if let Some(connections) = self.connections_by_thread.remove(thread_id) {
            let key = ComponentNotificationKey::TokenUsage(thread_id.to_owned());
            for connection_id in connections {
                if let Some(entries) = self.entries.get_mut(&connection_id) {
                    entries.remove(&key);
                    if entries.is_empty() {
                        self.entries.remove(&connection_id);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct PendingCallbackRegistry {
    entries: HashMap<RequestId, PendingCallbackEntry>,
    requests_by_connection: HashMap<ConnectionId, HashSet<RequestId>>,
    requests_by_thread: HashMap<ThreadId, HashSet<RequestId>>,
}

impl PendingCallbackRegistry {
    fn insert(&mut self, id: RequestId, entry: PendingCallbackEntry) {
        for &connection_id in &entry.connection_ids {
            self.requests_by_connection.entry(connection_id).or_default().insert(id.clone());
        }
        if let Some(thread_id) = entry.thread_id {
            self.requests_by_thread.entry(thread_id).or_default().insert(id.clone());
        }
        self.entries.insert(id, entry);
    }

    fn get(&self, id: &RequestId) -> Option<&PendingCallbackEntry> {
        self.entries.get(id)
    }

    fn remove_entry(&mut self, request_id: &RequestId) -> Option<(RequestId, PendingCallbackEntry)> {
        let (id, entry) = self.entries.remove_entry(request_id)?;
        for connection_id in &entry.connection_ids {
            remove_index_value(&mut self.requests_by_connection, connection_id, &id);
        }
        if let Some(thread_id) = &entry.thread_id {
            remove_index_value(&mut self.requests_by_thread, thread_id, &id);
        }
        Some((id, entry))
    }

    fn remove(&mut self, id: &RequestId) -> Option<PendingCallbackEntry> {
        self.remove_entry(id).map(|(_, entry)| entry)
    }

    fn remove_connection(
        &mut self,
        connection_id: ConnectionId,
        publication_stopped: bool,
    ) -> Vec<PendingCallbackEntry> {
        let mut orphaned = Vec::new();
        if let Some(ids) = self.requests_by_connection.remove(&connection_id) {
            for id in ids {
                let Some(entry) = self.entries.get_mut(&id) else { continue };
                entry.delivered_connection_ids.remove(&connection_id);
                entry.connection_ids.remove(&connection_id);
                // Once publication is frozen, even a picker can no longer reattach.
                if entry.connection_ids.is_empty()
                    && (entry.artifact_picker_deadline.is_none() || publication_stopped)
                    && let Some(entry) = self.remove(&id)
                {
                    orphaned.push(entry);
                }
            }
        }
        orphaned
    }

    fn remove_thread(&mut self, thread_id: ThreadId) -> Vec<PendingCallbackEntry> {
        self.requests_by_thread.remove(&thread_id).into_iter().flatten()
            .filter_map(|id| self.remove(&id)).collect()
    }

    /// Returns whether the entry exists and no published recipient remains.
    fn retain_published_recipients(&mut self, id: &RequestId) -> bool {
        let Some(entry) = self.entries.get_mut(id) else { return false };
        entry.connection_ids.retain(|connection_id| {
            let delivered = entry.delivered_connection_ids.contains(connection_id);
            if !delivered {
                remove_index_value(&mut self.requests_by_connection, connection_id, id);
            }
            delivered
        });
        entry.connection_ids.is_empty()
    }

    fn record_replay(&mut self, id: &RequestId, connection_id: ConnectionId) {
        if let Some(entry) = self.entries.get_mut(id) {
            if entry.connection_ids.insert(connection_id) {
                self.requests_by_connection.entry(connection_id).or_default().insert(id.clone());
            }
            entry.delivered_connection_ids.insert(connection_id);
        }
    }
}

struct PendingCallbackEntry {
    // Every terminal removal drops this guard, including cancellation cleanup.
    _settlement: tokio_util::sync::DropGuard,
    settlement: CancellationToken,
    callback: oneshot::Sender<ClientRequestResult>,
    thread_id: Option<ThreadId>,
    request: Arc<ServerRequest>,
    /// Present only for a host-owned picker; its original turn owns expiry.
    artifact_picker_deadline: Option<tokio::time::Instant>,
    /// Selected recipients plus replay targets, used for publication and retirement.
    connection_ids: HashSet<ConnectionId>,
    /// Successful initial or replay publication; only these peers may settle the callback.
    delivered_connection_ids: HashSet<ConnectionId>,
}

impl PendingCallbackEntry {
    fn artifact_picker_expired(&self) -> bool {
        self.artifact_picker_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }

}

/// Owning response receiver. Dropping it before settlement removes the callback
/// and its replay authority without requiring the originating runtime to be alive.
pub struct PendingClientRequest {
    // Drop this before the receiver, so an abandoned callback is removed first.
    _registration: Option<PendingCallbackRegistration>,
    receiver: oneshot::Receiver<ClientRequestResult>,
}

impl PendingClientRequest {
    fn unregistered(receiver: oneshot::Receiver<ClientRequestResult>) -> Self {
        Self {
            _registration: None,
            receiver,
        }
    }
}

impl Future for PendingClientRequest {
    type Output = std::result::Result<ClientRequestResult, oneshot::error::RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().receiver).poll(cx)
    }
}

struct PendingCallbackRegistration {
    callbacks: Arc<StdMutex<PendingCallbackRegistry>>,
    request_id: RequestId,
}

impl Drop for PendingCallbackRegistration {
    fn drop(&mut self) {
        let removed = {
            self.callbacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.request_id)
        };
        // Drop the sender after releasing the registry mutex; cancellation must
        // not depend on another async task or the originating runtime surviving.
        drop(removed);
    }
}

enum TakeCallbackResult {
    Taken(RequestId, Box<PendingCallbackEntry>),
    Unauthorized,
    Missing,
}

struct PendingTurnDeliveryReceipt {
    connection_id: ConnectionId,
    receiver: Option<oneshot::Receiver<Instant>>,
    filtered: Option<oneshot::Receiver<()>>,
    immediate_outcome: Option<TurnDeliveryOutcomeKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnDeliveryOutcomeKind {
    Success,
    Filtered,
    Failure,
    Timeout,
    ShutdownCancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TurnDeliveryOutcome {
    connection_id: ConnectionId,
    kind: TurnDeliveryOutcomeKind,
    successful_elapsed_ms: Option<u64>,
    post_core_delivery_latency_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotificationEnqueue {
    Enqueued,
    RouteClosed,
    Cancelled,
    Shutdown,
    LaneClosed,
    Deadline,
}

impl NotificationEnqueue {
    fn turn_outcome(self) -> Option<TurnDeliveryOutcomeKind> {
        match self {
            Self::Enqueued => None,
            Self::Deadline => Some(TurnDeliveryOutcomeKind::Timeout),
            Self::Shutdown => Some(TurnDeliveryOutcomeKind::ShutdownCancelled),
            Self::RouteClosed | Self::Cancelled | Self::LaneClosed => Some(TurnDeliveryOutcomeKind::Failure),
        }
    }
}
impl ThreadScopedOutgoingMessageSender {
    /// Dispatches a terminal turn notification to one frozen target set and
    /// collects transport writer receipts without delaying core completion.
    pub async fn send_server_notification_with_receipts(
        &self,
        notification: ServerNotification,
        origin_connection_id: Option<ConnectionId>,
    ) {
        self.outgoing
            .analytics_events_client
            .track_notification(&notification);

        let ServerNotification::TurnCompleted(completed) = &notification else {
            if !self.connection_ids.is_empty() {
                self.outgoing
                    .send_thread_notification(self.connection_ids.as_slice(), notification)
                    .await;
            }
            return;
        };
        let turn_id = completed.turn.id.clone();
        let core_completed_at = completed
            .timing
            .as_ref()
            .and_then(|timing| timing.activity_timeline.as_ref())
            .and_then(codex_protocol::timing::TurnTimingTimeline::local_end_instant);
        // Legacy/coarse wall epochs cannot prove same-domain elapsed. Keep
        // that latency unknown; writer-relative elapsed remains observable.

        let mut target_connection_ids = self.connection_ids.as_ref().clone();
        target_connection_ids.sort_unstable_by_key(|connection_id| connection_id.0);
        target_connection_ids.dedup();
        self.outgoing
            .dispatch_turn_completed_with_receipts(
                self.thread_id,
                turn_id,
                target_connection_ids,
                origin_connection_id,
                core_completed_at,
                notification,
            )
            .await;
    }

    pub fn new(
        outgoing: Arc<OutgoingMessageSender>,
        connection_ids: Vec<ConnectionId>,
        thread_id: ThreadId,
    ) -> Self {
        Self::new_with_experimental_api_connections(
            outgoing,
            connection_ids.clone(),
            connection_ids,
            thread_id,
        )
    }

    pub fn new_with_experimental_api_connections(
        outgoing: Arc<OutgoingMessageSender>,
        mut connection_ids: Vec<ConnectionId>,
        mut experimental_api_connection_ids: Vec<ConnectionId>,
        thread_id: ThreadId,
    ) -> Self {
        let mut seen = HashSet::new();
        connection_ids.retain(|id| seen.insert(*id));
        seen.clear();
        experimental_api_connection_ids.retain(|id| seen.insert(*id));
        Self {
            outgoing,
            connection_ids: Arc::new(connection_ids),
            experimental_api_connection_ids: Arc::new(experimental_api_connection_ids),
            thread_id,
        }
    }

    /// Failed admission has no callback ID, but still completes the response path.
    pub async fn send_request(
        &self,
        payload: ServerRequestPayload,
    ) -> (Option<RequestId>, PendingClientRequest) {
        self.send_thread_request(payload, None).await
    }

    /// Keep this thread-scoped picker eligible for replay until the caller's
    /// deadline, while granting no reply authority to the disconnected client.
    pub async fn send_artifact_picker(
        &self,
        params: ToolRequestUserInputParams,
        deadline: tokio::time::Instant,
    ) -> (Option<RequestId>, PendingClientRequest) {
        self.send_thread_request(
            ServerRequestPayload::ToolRequestUserInput(params),
            Some(deadline),
        )
        .await
    }

    async fn send_thread_request(
        &self,
        payload: ServerRequestPayload,
        artifact_picker_deadline: Option<tokio::time::Instant>,
    ) -> (Option<RequestId>, PendingClientRequest) {
        let connection_ids = match &payload {
            ServerRequestPayload::DynamicToolCall(_) => {
                self.experimental_api_connection_ids.as_slice()
            }
            _ => self.connection_ids.as_slice(),
        };
        match self
            .outgoing
            .send_request_with_picker_deadline(
                Some(connection_ids),
                payload,
                Some(self.thread_id),
                artifact_picker_deadline,
            )
            .await
        {
            Ok((id, receiver)) => (Some(id), receiver),
            Err(error) => {
                let (sender, receiver) = oneshot::channel();
                let _ = sender.send(Err(error));
                (None, PendingClientRequest::unregistered(receiver))
            }
        }
    }

    /// Claim an unanswered request without racing an admitted client reply.
    pub fn cancel_request_sync(&self, id: &RequestId) -> bool {
        self.outgoing.cancel_request_sync(id)
    }

    pub fn track_effective_permissions_approval_response(
        &self,
        request_id: RequestId,
        response: RequestPermissionsResponse,
    ) {
        self.outgoing
            .analytics_events_client
            .track_effective_permissions_approval_response(
                now_unix_timestamp_ms(),
                request_id,
                response,
            );
    }

    pub async fn send_server_notification(&self, notification: ServerNotification) {
        self.outgoing
            .analytics_events_client
            .track_notification(&notification);
        if self.connection_ids.is_empty() {
            return;
        }
        self.outgoing
            .send_thread_notification(self.connection_ids.as_slice(), notification)
            .await;
    }

    pub async fn send_experimental_notification_to_subscriber(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
    ) {
        if self.experimental_api_connection_ids.contains(&connection_id) {
            self.outgoing
                .send_thread_notification(&[connection_id], notification)
                .await;
        }
    }

    pub async fn send_component_notification_if_changed(
        &self,
        notification: ServerNotification,
    ) {
        if self
            .outgoing
            .send_component_notification_to_connections(
                self.connection_ids.as_slice(),
                &notification,
                false,
            )
            .await
        {
            self.outgoing
                .analytics_events_client
                .track_notification(&notification);
        }
    }

    pub async fn abort_pending_server_requests(&self) {
        self.outgoing
            .cancel_requests_for_thread(
                self.thread_id,
                Some({
                    let mut error = internal_error(
                        "client request resolved because the turn state was changed",
                    );
                    error.data = Some(serde_json::json!({
                        "reason": TURN_TRANSITION_PENDING_REQUEST_ERROR_REASON,
                    }));
                    error
                }),
            )
            .await
    }

    pub async fn send_response<T>(&self, request_id: ConnectionRequestId, response: T)
    where
        T: Into<ClientResponsePayload>,
    {
        self.outgoing.send_response(request_id, response).await;
    }

    pub async fn send_response_before<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
        deadline: tokio::time::Instant,
    ) where
        T: Into<ClientResponsePayload>,
    {
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "bounded_response", &self.thread_id.to_string(), "", "",
            serde_json::json!({"connection_id":request_id.connection_id.0,
                "request_id":request_id.request_id, "boundary":"server_response_attempt_not_client_receipt"}));
        let mut context = None;
        let mut route = None;
        let result = tokio::time::timeout_at(deadline, async {
            context = self.outgoing.request_context(&request_id);
            route = self.outgoing.request_delivery_route(&request_id, context.as_ref()).await;
            self.outgoing
                .send_response_as_inner(
                    request_id.clone(),
                    response,
                    /*thread_originator*/ None,
                    /*receipt*/ None,
                    Some(ResponseEnqueueCutoff {
                        deadline,
                        context: context.clone(),
                        route: route.clone(),
                    }),
                )
                .await
        })
        .await;
        if !matches!(result, Ok(Ok(_))) {
            // Cleanup for either deadline path must run outside the timeout.
            if let Some(route) = &route {
                self.outgoing.fail_captured_delivery(request_id.connection_id, route).await;
            } else {
                // The deadline may expire during context or route lookup,
                // before the response path can capture its delivery token.
                // Connection IDs are allocated once for each connection.
                self.outgoing.fail_connection_delivery(request_id.connection_id).await;
            }
            self.outgoing.finish_request_context(context.as_ref());
            observation.finish("deadline_expired", serde_json::Value::Null);
        } else {
            observation.finish("owner_returned", serde_json::Value::Null);
        }
    }

    /// Bound the terminal acknowledgement even when pause persistence failed.
    pub async fn send_error_before(
        &self,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        deadline: tokio::time::Instant,
    ) {
        let mut context = None;
        let mut route = None;
        let result = tokio::time::timeout_at(deadline, async {
            context = self.outgoing.request_context(&request_id);
            route = self.outgoing.request_delivery_route(&request_id, context.as_ref()).await;
            let Some(route) = route.clone() else {
                self.outgoing.finish_request_context(context.as_ref());
                return Ok(false);
            };
            self.outgoing
                .send_error_on_route(
                    context.clone(),
                    request_id.clone(),
                    error,
                    Some(deadline),
                    route,
                )
                .await
        })
        .await;
        if !matches!(result, Ok(Ok(_))) {
            if let Some(route) = &route {
                self.outgoing.fail_captured_delivery(request_id.connection_id, route).await;
            } else {
                self.outgoing.fail_connection_delivery(request_id.connection_id).await;
            }
            self.outgoing.finish_request_context(context.as_ref());
        }
    }

    pub async fn send_error(
        &self,
        request_id: ConnectionRequestId,
        error: impl Into<JSONRPCErrorError>,
    ) {
        self.outgoing.send_error(request_id, error).await;
    }
}

impl OutgoingMessageSender {
    pub fn new(
        sender: mpsc::Sender<OutgoingEnvelope>,
        analytics_events_client: AnalyticsEventsClient,
    ) -> Self {
        Self {
            outstanding: Arc::new(tokio::sync::Semaphore::new(1024)),
            outstanding_control: Arc::new(tokio::sync::Semaphore::new(64)),
            outstanding_bytes: Arc::new(tokio::sync::Semaphore::new(32 * 1024 * 1024)),
            next_server_request_id: AtomicI64::new(0),
            rejection_slots: Arc::new(tokio::sync::Semaphore::new(64)),
            sender,
            notification_sender: None,
            active_connections: Arc::new(Mutex::new(HashMap::new())),
            dynamic_tool_owners: Mutex::new(DynamicToolOwners::default()),
            request_id_to_callback: Arc::new(StdMutex::new(PendingCallbackRegistry::default())),
            request_publication_stopped: CancellationToken::new(),
            request_contexts: StdMutex::new(HashMap::new()),
            component_notification_cache: StdMutex::new(ComponentNotificationCache::default()),
            analytics_events_client,
            delivery_tasks: TaskTracker::new(),
            delivery_shutdown: CancellationToken::new(),
            delivery_accepting: Mutex::new(true),
        }
    }

    pub fn with_notification_sender(
        mut self,
        sender: mpsc::Sender<OutgoingEnvelope>,
    ) -> Self {
        self.notification_sender = Some(sender);
        self
    }

    /// Observe the host's forced shutdown, not the beginning of its drain grace.
    pub fn with_delivery_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.delivery_shutdown = shutdown;
        self
    }

    fn notification_sender(&self) -> &mpsc::Sender<OutgoingEnvelope> {
        self.notification_sender.as_ref().unwrap_or(&self.sender)
    }

    pub fn has_separate_notification_lane(&self) -> bool {
        self.notification_sender.is_some()
    }

    fn publication_fence(
        &self,
        allow_filtering: bool,
    ) -> (Option<OutgoingWriteReceipt>, RoutePublicationFence) {
        if !self.has_separate_notification_lane() {
            return (None, RoutePublicationFence { writer: None, filtered: None });
        }
        let (writer, writer_rx) = oneshot::channel();
        let (filtered, filtered_rx) = if allow_filtering {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        (
            Some(OutgoingWriteReceipt { writer, filtered }),
            RoutePublicationFence {
                writer: Some(writer_rx),
                filtered: filtered_rx,
            },
        )
    }

    pub async fn admit_request_work(
        &self,
        context: &mut RequestContext,
        bytes: usize,
        control: bool,
    ) -> bool {
        // Controls have an independent finite envelope: at most 64 global / 8
        // connection owners, each no larger than 64 KiB (4 MiB / 512 KiB).
        // They must never depend on the saturated ordinary byte semaphores.
        if control && bytes > 64 * 1024 {
            return false;
        }
        let bytes = if control { 0 } else { bytes };
        let Ok(bytes) = u32::try_from(bytes) else {
            return false;
        };
        let connections = self.active_connections.lock().await;
        let Some(connection) = connections.get(&context.request_id.connection_id) else {
            return false;
        };
        let (global, local) = if control {
            (&self.outstanding_control, &connection.outstanding_control)
        } else {
            (&self.outstanding, &connection.outstanding)
        };
        let Ok(global) = Arc::clone(global).try_acquire_owned() else {
            return false;
        };
        let Ok(local) = Arc::clone(local).try_acquire_owned() else {
            return false;
        };
        let Ok(global_bytes) = Arc::clone(&self.outstanding_bytes).try_acquire_many_owned(bytes)
        else {
            return false;
        };
        let Ok(local_bytes) =
            Arc::clone(&connection.outstanding_bytes).try_acquire_many_owned(bytes)
        else {
            return false;
        };
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_contexts = contexts.entry(context.request_id.connection_id).or_default();
        if request_contexts.get(&context.request_id.request_id)
            .is_some_and(|current| !Arc::ptr_eq(&current.generation, &context.generation))
        {
            return false;
        }
        context.delivery_route = Some(connection.delivery_route());
        context.work_lease = Some(Arc::new(RequestWorkLease {
            _global: global,
            _connection: local,
            _global_bytes: global_bytes,
            _connection_bytes: local_bytes,
        }));
        request_contexts.insert(context.request_id.request_id.clone(), context.clone());
        true
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Hold active connections while registering so a closed connection cannot regain dynamic tool ownership"
    )]
    pub async fn register_dynamic_tool_owner(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
    ) -> bool {
        // Share active -> owners ordering with disconnect and fresh-call routing.
        // A registration cannot recreate ownership for a closed connection.
        let active_connections = self.active_connections.lock().await;
        if !active_connections.get(&connection_id).is_some_and(|connection| {
            connection.initialized.load(Ordering::Acquire)
                && !connection.delivery_failure.is_cancelled()
        }) {
            return false;
        }
        self.dynamic_tool_owners
            .lock()
            .await
            .insert(thread_id, connection_id);
        true
    }

    pub async fn forget_dynamic_tool_owner(&self, thread_id: ThreadId) {
        self.dynamic_tool_owners.lock().await.remove(&thread_id);
    }

    pub async fn register_request_context(&self, mut request_context: RequestContext) -> bool {
        let active = self.active_connections.lock().await;
        if let Some(connection) = active.get(&request_context.request_id.connection_id) {
            if connection.delivery_failure.is_cancelled() {
                return false;
            }
            request_context.delivery_route = Some(connection.delivery_route());
        }
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request_contexts = contexts.entry(request_context.request_id.connection_id).or_default();
        match request_contexts.entry(request_context.request_id.request_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(request_context);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }


    pub async fn connection_opened_with_runtime(
        &self,
        connection_id: ConnectionId,
        origin: codex_app_server_transport::ConnectionOrigin,
        initialized: Arc<AtomicBool>,
        delivery_failure: CancellationToken,
    ) {
        let mut active = self.active_connections.lock().await;
        self.component_notification_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_connection(connection_id);
        active.insert(
            connection_id,
            ActiveConnection {
                outstanding: Arc::new(tokio::sync::Semaphore::new(64)),
                outstanding_control: Arc::new(tokio::sync::Semaphore::new(8)),
                // A maximum-size fs/writeFile request includes base64 expansion.
                outstanding_bytes: Arc::new(tokio::sync::Semaphore::new(16 * 1024 * 1024)),
                initialized,
                supports_openai_form_elicitation: false,
                experimental_api_enabled: false,
                file_change_effects: false,
                remote_control: matches!(
                    origin,
                    codex_app_server_transport::ConnectionOrigin::RemoteControl
                ),
                delivery_failure: Arc::new(delivery_failure),
            },
        );
    }

    pub async fn set_connection_capabilities(
        &self,
        connection_id: ConnectionId,
        experimental_api_enabled: bool,
        supports_openai_form_elicitation: bool,
        file_change_effects: bool,
    ) {
        if let Some(connection) = self.active_connections.lock().await.get_mut(&connection_id) {
            connection.experimental_api_enabled = experimental_api_enabled;
            connection.supports_openai_form_elicitation = supports_openai_form_elicitation;
            connection.file_change_effects = file_change_effects;
        }
    }

    /// Delivers a thread notification, keeping settled file bodies for the
    /// connections that requested them. Every completed file change otherwise
    /// repeats whole files to clients that only render the diff.
    async fn send_thread_notification(
        &self,
        connection_ids: &[ConnectionId],
        mut notification: ServerNotification,
    ) {
        if completed_file_change_effects(&mut notification).is_none() {
            self.send_server_notification_to_connections(connection_ids, notification)
                .await;
            return;
        }

        let (requested, remaining) = {
            let active = self.active_connections.lock().await;
            let mut requested = Vec::new();
            let mut remaining = Vec::new();
            for &id in connection_ids {
                if let Some(connection) = active.get(&id)
                    && !connection.delivery_failure.is_cancelled()
                {
                    if connection.file_change_effects {
                        requested.push(id);
                    } else {
                        remaining.push(id);
                    }
                }
            }
            (requested, remaining)
        };

        // An empty target list means broadcast; never widen delivery here.
        if !requested.is_empty() {
            if remaining.is_empty() {
                self.send_server_notification_to_connections(&requested, notification)
                    .await;
                return;
            }
            self.send_server_notification_to_connections(&requested, notification.clone())
                .await;
        }
        if !remaining.is_empty() {
            if let Some(effects) = completed_file_change_effects(&mut notification) {
                *effects = None;
            }
            self.send_server_notification_to_connections(&remaining, notification)
                .await;
        }
    }

    pub async fn connection_is_remote_control(&self, connection_id: ConnectionId) -> bool {
        self.active_connections
            .lock()
            .await
            .get(&connection_id)
            .is_some_and(|connection| connection.remote_control)
    }

    async fn delivery_route(&self, connection_id: ConnectionId) -> Option<DeliveryRoute> {
        self.active_connections
            .lock()
            .await
            .get(&connection_id)
            .filter(|route| !route.delivery_failure.is_cancelled())
            .map(ActiveConnection::delivery_route)
    }

    async fn request_delivery_route(
        &self,
        request_id: &ConnectionRequestId,
        context: Option<&RequestContext>,
    ) -> Option<DeliveryRoute> {
        // Once a request is registered, route capture cannot introduce another
        // cancellation point between reading its claim and arming terminal delivery.
        match context.and_then(|context| context.delivery_route.as_ref()) {
            Some(route) => (!route.failed.is_cancelled()).then(|| route.clone()),
            None => self.delivery_route(request_id.connection_id).await,
        }
    }

    async fn fail_captured_delivery(&self, connection_id: ConnectionId, route: &DeliveryRoute) {
        let active = self.active_connections.lock().await;
        if route.is_current(active.get(&connection_id)) {
            route.fail();
        }
    }

    async fn broadcast_failure_targets(&self) -> Vec<(ConnectionId, DeliveryRoute)> {
        self.active_connections.lock().await.iter()
            .filter(|(_, route)| {
                route.initialized.load(Ordering::Acquire) && !route.delivery_failure.is_cancelled()
            })
            .map(|(connection_id, route)| (*connection_id, route.delivery_route()))
            .collect()
    }

    async fn fail_captured_broadcast(&self, targets: Vec<(ConnectionId, DeliveryRoute)>) {
        let active = self.active_connections.lock().await;
        for (connection_id, route) in targets {
            if route.is_current(active.get(&connection_id)) {
                route.fail();
            }
        }
    }

    pub async fn fail_all_connection_delivery(&self) {
        for connection in self.active_connections.lock().await.values() {
            connection.initialized.store(false, Ordering::Release);
            connection.delivery_failure.cancel();
        }
    }

    pub async fn fail_connection_delivery(&self, connection_id: ConnectionId) {
        if let Some(connection) = self.active_connections.lock().await.get(&connection_id) {
            connection.initialized.store(false, Ordering::Release);
            connection.delivery_failure.cancel();
        }
    }

    pub async fn retire_connection_callbacks(&self, connection_id: ConnectionId) {
        let orphaned_entries = {
            // Registration and replay use the same active -> callbacks lock order.
            // Removing the connection while holding the active lock prevents a
            // later registration from authorizing only this closed connection.
            let mut active_connections = Arc::clone(&self.active_connections).lock_owned().await;
            if let Some(connection) = active_connections.remove(&connection_id) {
                connection.delivery_failure.cancel();
            }
            self.dynamic_tool_owners
                .lock()
                .await
                .remove_connection(connection_id);
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let publication_stopped = self.request_publication_stopped.is_cancelled();
            request_id_to_callback.remove_connection(connection_id, publication_stopped)
        };
        for entry in orphaned_entries {
            let request_id = entry.request.id().clone();
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), request_id.clone());
            if let Err(err) = entry.callback.send(Err(internal_error(
                ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR,
            ))) {
                warn!("could not notify callback for {request_id:?} due to: {err:?}");
            }
        }
    }

    /// Reclaim request metadata after the closed peer's handlers have drained.
    pub async fn finish_connection_closed(&self, connection_id: ConnectionId) {
        let contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&connection_id);
        drop(contexts);
        self.component_notification_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_connection(connection_id);
        self.analytics_events_client
            .track_connection_closed(connection_id.0);
    }

    async fn send_component_notification_to_connections(
        &self,
        connection_ids: &[ConnectionId],
        notification: &ServerNotification,
        force: bool,
    ) -> bool {
        // Register every live recipient before awaiting capacity. A later update
        // to c2 supersedes this publication even if c1 stalls the fanout first.
        // Use the same active -> cache lock order for registration, publication
        // and failure; generation retirement and route failure are one decision.
        let targets = {
            let active = self.active_connections.lock().await;
            let mut cache = self.component_notification_cache.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut snapshot = None;
            let mut seen = HashSet::new();
            connection_ids.iter().filter_map(|&id| {
                let connection = active.get(&id)?;
                if connection.delivery_failure.is_cancelled() || !seen.insert(id) {
                    return None;
                }
                let owner = cache.begin_publication(&self.component_notification_cache, id, notification, force, &mut snapshot)?;
                Some((id, connection.delivery_route(), owner))
            }).collect::<Vec<_>>()
        };
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let mut published = false;
        for (connection_id, route, owner) in targets {
            let permit = tokio::select! {
                biased;
                _ = owner.generation.cancelled() => continue,
                _ = route.failed.cancelled() => continue,
                _ = self.delivery_shutdown.cancelled() => break,
                result = tokio::time::timeout_at(deadline, self.notification_sender().reserve()) => {
                    result.ok().and_then(std::result::Result::ok)
                }
            };
            let message = permit.as_ref().map(|_| OutgoingMessage::AppServerNotification(notification.clone()));
            let active = self.active_connections.lock().await;
            let mut cache = self.component_notification_cache.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !route.is_current(active.get(&connection_id))
                || self.delivery_shutdown.is_cancelled()
                || owner.generation.is_cancelled()
            {
                continue;
            }
            match (permit, message) {
                (Some(permit), Some(message)) if tokio::time::Instant::now() < deadline => {
                    permit.send(OutgoingEnvelope::ToConnection {
                        connection_id,
                        message,
                        write_complete_tx: None,
                    });
                    cache.record_publication(&owner);
                    published = true;
                }
                _ => {
                    warn!(?connection_id, "component notification delivery failed or exceeded its budget");
                    route.fail();
                }
            }
        }
        published
    }

    pub async fn send_initial_component_notification_to_connection(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
    ) {
        self.send_component_notification_to_connections(&[connection_id], &notification, true)
            .await;
    }

    pub async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<W3cTraceContext> {
        self.request_context(request_id).and_then(|context| context.request_trace())
    }

    pub async fn record_request_turn_id(
        &self,
        request_id: &ConnectionRequestId,
        turn_id: &str,
    ) {
        if let Some(request_context) = self.request_context(request_id) {
            request_context.record_turn_id(turn_id);
        }
    }

    /// Bind the admitted turn to the exact RPC occurrence. A trace span's turn
    /// attribute is not retained in the diagnostic journal.
    pub async fn record_turn_start_scope(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: ThreadId,
        turn_id: &str,
    ) {
        if let Some(context) = self.request_context(request_id) {
            context.record_turn_id(turn_id);
            if let Some(operation) = context.mobile_observation_id() {
                let kind = if operation.starts_with("local:") {
                    "local_rpc_turn_scope"
                } else {
                    "mobile_rpc_turn_scope"
                };
                let _ = codex_protocol::timing::observations::record(
                    kind, &thread_id.to_string(), turn_id, operation,
                    serde_json::json!({"connection_id": request_id.connection_id.0}),
                );
            }
        }
    }

    fn request_context(&self, request_id: &ConnectionRequestId) -> Option<RequestContext> {
        self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&request_id.connection_id)?
            .get(&request_id.request_id)
            .cloned()
    }

    fn finish_request_context(&self, context: Option<&RequestContext>) {
        if let Some(context) = context {
            self.remove_request_context(context, || {});
        }
    }

    fn remove_request_context(&self, context: &RequestContext, before_remove: impl FnOnce()) {
        let mut contexts = self.request_contexts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let std::collections::hash_map::Entry::Occupied(mut connection) =
            contexts.entry(context.request_id.connection_id) else {
                return;
            };
        let requests = connection.get_mut();
        if let std::collections::hash_map::Entry::Occupied(request) =
            requests.entry(context.request_id.request_id.clone())
            && Arc::ptr_eq(&request.get().generation, &context.generation)
        {
            before_remove();
            let removed = request.remove();
            if requests.is_empty() {
                connection.remove();
            }
            drop(contexts);
            drop(removed);
        }
    }





    /// Stop standalone cleanup from issuing or replaying server requests.
    /// Keep callbacks only for peers whose request publication already committed.
    pub fn stop_server_request_publication(&self) {
        let unpublished = {
            // Initial publication and replay both commit under this same fence.
            // Do not stop the output lane: retained work still owes terminal output.
            let mut callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.request_publication_stopped.cancel();
            let ids = callbacks.entries.keys().cloned().collect::<Vec<_>>();
            let mut unpublished = Vec::new();
            for id in &ids {
                if callbacks.retain_published_recipients(id)
                    && let Some(entry) = callbacks.remove(id)
                {
                    unpublished.push(entry);
                }
            }
            unpublished
        };
        for entry in unpublished {
            let _ = entry.callback.send(Err(internal_error(
                ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR,
            )));
        }
    }

    fn next_request_id(&self) -> std::result::Result<RequestId, JSONRPCErrorError> {
        self.next_server_request_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map(RequestId::from)
            .map_err(|_| internal_error("app-server request IDs are exhausted"))
    }

    /// Keep callback cleanup owned by the operation during both delivery and
    /// response waiting, including when a caller's deadline drops this future.
    pub async fn send_request_to_connections_and_wait(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
    ) -> std::result::Result<ClientRequestResult, oneshot::error::RecvError> {
        let (_, receiver) = match self
            .send_request_to_connections(connection_ids, request, thread_id)
            .await
        {
            Ok(pending) => pending,
            Err(error) => return Ok(Err(error)),
        };
        receiver.await
    }

    pub async fn send_request_to_connections(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
    ) -> std::result::Result<(RequestId, PendingClientRequest), JSONRPCErrorError> {
        self.send_request_with_picker_deadline(connection_ids, request, thread_id, None)
            .await
    }

    async fn send_request_with_picker_deadline(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
        artifact_picker_deadline: Option<tokio::time::Instant>,
    ) -> std::result::Result<(RequestId, PendingClientRequest), JSONRPCErrorError> {
        if let ServerRequestPayload::ToolRequestUserInput(params) = &request {
            let mut ids = HashSet::with_capacity(params.questions.len());
            if params.questions.iter().any(|question| !ids.insert(question.id.as_str())) {
                return Err(internal_error("user input question IDs must be unique"));
            }
        }
        let id = self.next_request_id()?;
        let outgoing_message_id = id.clone();
        if self.request_publication_stopped.is_cancelled() {
            return Err(internal_error(ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR));
        }
        let request = Arc::new(request.request_with_id(outgoing_message_id.clone()));
        let explicit_recipients = connection_ids.is_some();
        // Keep the active-connection snapshot locked through callback registration.
        // Explicit target sets are only a capability/subscription filter; transport
        // liveness remains authoritative here.
        let active_connections = Arc::clone(&self.active_connections).lock_owned().await;
        let dynamic_owner = match thread_id {
            Some(thread_id) => self
                .dynamic_tool_owners
                .lock()
                .await
                .owner_by_thread
                .get(&thread_id)
                .copied(),
            None => None,
        };
        let mut target_connection_ids = match connection_ids {
            Some(connection_ids) => {
                let mut seen = HashSet::new();
                connection_ids
                    .iter()
                    .copied()
                    .filter(|connection_id| {
                        seen.insert(*connection_id)
                            && active_connections
                                .get(connection_id)
                                .is_some_and(|connection| connection.accepts_request(&request))
                    })
                    .collect::<Vec<_>>()
            }
            None => active_connections
                .iter()
                .filter_map(|(connection_id, connection)| {
                    connection
                        .accepts_request(&request)
                        .then_some(*connection_id)
                })
                .collect(),
        };
        if matches!(request.as_ref(), ServerRequest::DynamicToolCall { .. }) {
            if let Some(owner) = dynamic_owner {
                target_connection_ids.retain(|id| *id == owner);
            } else if target_connection_ids.len() != 1 {
                // Legacy/resumed registrations can use a sole eligible client,
                // but subscription alone cannot choose among several executors.
                target_connection_ids.clear();
            }
        }
        let authorized_connection_ids = target_connection_ids.iter().copied().collect();
        let targets = target_connection_ids.iter().filter_map(|&id| {
            active_connections.get(&id).map(|connection| (id, connection.delivery_route()))
        }).collect::<Vec<_>>();

        let (tx_approve, rx_approve) = oneshot::channel();
        if target_connection_ids.is_empty() && artifact_picker_deadline.is_none() {
            let message = if explicit_recipients {
                NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR
            } else {
                NO_INITIALIZED_CONNECTIONS_ERROR
            };
            let _ = tx_approve.send(Err(internal_error(message)));
            return Ok((outgoing_message_id, PendingClientRequest::unregistered(rx_approve)));
        }
        let settlement = CancellationToken::new();
        {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.request_publication_stopped.is_cancelled() {
                return Err(internal_error(ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR));
            }
            request_id_to_callback.insert(
                id,
                PendingCallbackEntry {
                    _settlement: settlement.clone().drop_guard(),
                    settlement: settlement.clone(),
                    callback: tx_approve,
                    thread_id,
                    request: Arc::clone(&request),
                    artifact_picker_deadline,
                    connection_ids: authorized_connection_ids,
                    delivered_connection_ids: HashSet::new(),
                },
            );
        }
        // From registration until this method returns, every await is a
        // cancellation point. Remove the callback if the send future is
        // dropped before its receiver can take ownership of that cleanup.
        let pending_registration = PendingCallbackRegistration {
            callbacks: Arc::clone(&self.request_id_to_callback),
            request_id: outgoing_message_id.clone(),
        };
        drop(active_connections);

        let mut send_error = None;
        let mut analytics_connection_id = None;
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        for (connection_id, route) in targets {
            let permit = tokio::select! {
                biased;
                _ = settlement.cancelled() => break,
                _ = self.request_publication_stopped.cancelled() => break,
                _ = route.failed.cancelled() => continue,
                _ = self.delivery_shutdown.cancelled() => {
                    send_error = Some("request delivery was cancelled by shutdown");
                    break;
                }
                result = tokio::time::timeout_at(delivery_deadline, self.sender.reserve()) => {
                    match result {
                        Ok(Ok(permit)) => permit,
                        Ok(Err(_)) => {
                            send_error = Some("request output channel is closed");
                            break;
                        }
                        Err(_) => {
                            send_error = Some("request delivery exceeded the resource delivery budget");
                            break;
                        }
                    }
                }
            };
            let envelope = OutgoingEnvelope::ToConnection {
                connection_id,
                message: OutgoingMessage::Request(request.as_ref().clone()),
                write_complete_tx: None,
            };
            // Cancellation and recipient disconnect can remove this authority
            // while capacity and payload preparation are pending. Publish only
            // while it remains live under the same callback fence as replay.
            let active = self.active_connections.lock().await;
            if !active.get(&connection_id).is_some_and(|connection| {
                route.is_current(Some(connection)) && connection.accepts_request(&request)
            }) {
                continue;
            }
            let mut callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.request_publication_stopped.is_cancelled() {
                break;
            }
            let Some(entry) = callbacks.entries.get_mut(&outgoing_message_id) else {
                break;
            };
            if !entry.connection_ids.contains(&connection_id) || entry.artifact_picker_expired() {
                continue;
            }
            if self.delivery_shutdown.is_cancelled() {
                send_error = Some("request delivery was cancelled by shutdown");
                break;
            }
            if tokio::time::Instant::now() >= delivery_deadline {
                send_error = Some("request delivery exceeded the resource delivery budget");
                break;
            }
            if entry.delivered_connection_ids.insert(connection_id) {
                permit.send(envelope);
                analytics_connection_id.get_or_insert(connection_id);
            }
        }
        if let Some(connection_id) = analytics_connection_id {
            self.analytics_events_client
                .track_server_request(connection_id.0, &request);
        }
        if let Some(err) = send_error {
            warn!("failed to send request {outgoing_message_id:?} to client: {err:?}");
        }

        // Eligibility can also disappear without a channel error. Reconcile
        // ordinary requests even when every initial target was merely skipped.
        // A picker with no current recipient can wait for replay until expiry,
        // but an actual delivery failure retains its existing terminal path.
        if artifact_picker_deadline.is_none() || send_error.is_some() {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let no_remaining_recipient =
                request_id_to_callback.retain_published_recipients(&outgoing_message_id);
            let undelivered_entry = no_remaining_recipient
                .then(|| request_id_to_callback.remove(&outgoing_message_id))
                .flatten();
            drop(request_id_to_callback);
            if let Some(entry) = undelivered_entry {
                let _ = entry.callback.send(Err(internal_error(
                    ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR,
                )));
            }
        }
        Ok((outgoing_message_id, PendingClientRequest {
            _registration: Some(pending_registration),
            receiver: rx_approve,
        }))
    }

    /// True only when all replay-eligible requests from the snapshot were
    /// enqueued or no longer need delivery. A delivery failure retires this
    /// route; callers must not continue the resume sequence as a success.
    #[must_use]
    pub async fn replay_requests_to_connection_for_thread(
        &self,
        connection_id: ConnectionId,
        thread_id: ThreadId,
        _experimental_api_enabled: bool,
    ) -> bool {
        enum ReplayStop {
            PublicationStopped,
            RouteClosed,
            Shutdown,
            LaneClosed,
            Deadline,
        }

        if self.request_publication_stopped.is_cancelled() {
            return false;
        }
        let observation = codex_protocol::timing::observations::Span::start(
            "request_replay", &thread_id.to_string(), "", &connection_id.0.to_string(),
            serde_json::json!({"scope":"eligible_pending_requests_not_dynamic_tool_reexecution"}));
        let (requests, route) = {
            let active = self.active_connections.lock().await;
            let Some(connection) = active.get(&connection_id).filter(|connection| {
                connection.initialized.load(Ordering::Acquire)
                    && !connection.delivery_failure.is_cancelled()
            }) else {
                observation.finish("route_closed", serde_json::Value::Null);
                return false;
            };
            let callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let requests = callbacks.requests_by_thread.get(&thread_id).into_iter().flatten()
                .filter_map(|request_id| {
                let entry = callbacks.get(request_id)?;
                if entry.artifact_picker_expired() {
                    return None;
                }
                // Execution may already have produced effects. Subscription
                // replay supplies no deduplication or result-reuse contract.
                if matches!(entry.request.as_ref(), ServerRequest::DynamicToolCall { .. })
                    || !connection.accepts_request(&entry.request)
                {
                    return None;
                }
                Some((request_id.clone(), entry.settlement.clone(), Arc::downgrade(&entry.request)))
            }).collect::<Vec<_>>();
            (requests, connection.delivery_route())
        };
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        if codex_protocol::timing::observations::enabled() {
            let _ = codex_protocol::timing::observations::record("request_replay_inventory",
                &thread_id.to_string(), "", &connection_id.0.to_string(), serde_json::json!({
                    "actual_count":requests.len(), "retention_complete":requests.len() <= 8192,
                    "expected_request_ids":requests.iter().take(8192).map(|(id, _, _)| id).collect::<Vec<_>>(),
                    "scope":"eligible_pending_requests_at_snapshot; settlement_can_remove_before_enqueue",
                    "budget_ms":RESOURCE_DELIVERY_TIMEOUT.as_millis()}));
        }
        let outcome = async {
            for (request_id, settlement, request) in requests {
                let permit = tokio::select! {
                    biased;
                    _ = self.request_publication_stopped.cancelled() => return Err(ReplayStop::PublicationStopped),
                    _ = route.failed.cancelled() => return Err(ReplayStop::RouteClosed),
                    _ = settlement.cancelled() => continue,
                    _ = self.delivery_shutdown.cancelled() => return Err(ReplayStop::Shutdown),
                    result = tokio::time::timeout_at(delivery_deadline, self.sender.reserve()) => {
                        match result {
                            Ok(Ok(permit)) => permit,
                            Ok(Err(_)) => return Err(ReplayStop::LaneClosed),
                            Err(_) => return Err(ReplayStop::Deadline),
                        }
                    }
                };
                // The replay inventory does not keep a settled request's payload alive.
                let Some(request) = request.upgrade() else { continue };
                let envelope = OutgoingEnvelope::ToConnection {
                    connection_id,
                    message: OutgoingMessage::Request(request.as_ref().clone()),
                    write_complete_tx: None,
                };
                // Revalidate route and callback authority after expensive copying
                // and keep both fenced through publication.
                let active = self.active_connections.lock().await;
                let connection = active.get(&connection_id).filter(|connection| {
                    route.is_current(Some(connection)) && connection.initialized.load(Ordering::Acquire)
                }).ok_or(ReplayStop::RouteClosed)?;
                let mut callbacks = self
                    .request_id_to_callback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.request_publication_stopped.is_cancelled() {
                    return Err(ReplayStop::PublicationStopped);
                }
                if self.delivery_shutdown.is_cancelled() {
                    return Err(ReplayStop::Shutdown);
                }
                let Some(entry) = callbacks.get(&request_id) else {
                    continue;
                };
                if entry.artifact_picker_expired() || !connection.accepts_request(&entry.request) {
                    continue;
                }
                if tokio::time::Instant::now() >= delivery_deadline {
                    return Err(ReplayStop::Deadline);
                }
                callbacks.record_replay(&request_id, connection_id);
                permit.send(envelope);
                drop(callbacks);
                drop(active);
                if codex_protocol::timing::observations::enabled() {
                    let _ = codex_protocol::timing::observations::record("request_replay_enqueued",
                        &thread_id.to_string(), "", &connection_id.0.to_string(),
                        serde_json::json!({"request_id":request_id,
                            "boundary":"queue_commit_not_peer_receipt"}));
                }
            }
            if self.request_publication_stopped.is_cancelled() {
                Err(ReplayStop::PublicationStopped)
            } else if self.delivery_shutdown.is_cancelled() {
                Err(ReplayStop::Shutdown)
            } else if route.failed.is_cancelled() {
                Err(ReplayStop::RouteClosed)
            } else {
                Ok(())
            }
        }.await;
        let result = match outcome {
            Ok(()) => "enqueued",
            Err(ReplayStop::PublicationStopped) => "publication_stopped",
            Err(ReplayStop::RouteClosed) => "route_closed",
            Err(ReplayStop::Shutdown) => "shutdown",
            Err(ReplayStop::LaneClosed | ReplayStop::Deadline) => {
                let reason = if matches!(outcome, Err(ReplayStop::LaneClosed)) {
                    "output_lane_closed"
                } else {
                    "delivery_deadline"
                };
                warn!(?connection_id, reason, "request replay could not complete");
                let active = self.active_connections.lock().await;
                if !self.request_publication_stopped.is_cancelled()
                    && !self.delivery_shutdown.is_cancelled()
                    && route.is_current(active.get(&connection_id))
                {
                    route.fail();
                }
                reason
            }
        };
        observation.finish(result, serde_json::Value::Null);
        outcome.is_ok()
    }

    pub async fn notify_client_response(
        &self,
        connection_id: ConnectionId,
        id: RequestId,
        result: Result,
    ) {
        let entry = self
            .take_request_callback_from_connection(connection_id, &id)
            .await;

        match entry {
            TakeCallbackResult::Taken(id, entry) => {
                if codex_protocol::timing::observations::enabled() {
                    let _ = codex_protocol::timing::observations::record("approval_response_received",
                        &entry.thread_id.map(|id| id.to_string()).unwrap_or_default(), "", &id.to_string(),
                        serde_json::json!({"connection_id":connection_id.0,
                            "scope":"server_request_response_not_runtime_resume",
                            "method":entry.request.method()}));
                }
                let completed_at_ms = now_unix_timestamp_ms();
                self.analytics_events_client.track_server_response(
                    completed_at_ms,
                    &entry.request,
                    &result,
                );
                if entry.callback.send(Ok(result)).is_err() {
                    warn!("could not notify callback for {id:?}: receiver closed");
                }
            }
            TakeCallbackResult::Unauthorized => {
                warn!(
                    "ignoring response for {id:?} from unauthorized connection {connection_id:?}"
                );
            }
            TakeCallbackResult::Missing => {
                warn!("could not find callback for {id:?}");
            }
        }
    }

    pub async fn notify_client_error(
        &self,
        connection_id: ConnectionId,
        id: RequestId,
        error: JSONRPCErrorError,
    ) {
        let entry = self
            .take_request_callback_from_connection(connection_id, &id)
            .await;

        match entry {
            TakeCallbackResult::Taken(id, entry) => {
                warn!("client responded with error for {id:?}: {error:?}");
                self.analytics_events_client
                    .track_server_request_aborted(now_unix_timestamp_ms(), id.clone());
                if entry.callback.send(Err(error)).is_err() {
                    warn!("could not notify callback for {id:?}: receiver closed");
                }
            }
            TakeCallbackResult::Unauthorized => {
                warn!("ignoring error for {id:?} from unauthorized connection {connection_id:?}");
            }
            TakeCallbackResult::Missing => {
                warn!("could not find callback for {id:?}");
            }
        }
    }

    pub fn cancel_request_sync(&self, id: &RequestId) -> bool {
        let entry = self.remove_request_callback_sync(id);
        if let Some((request_id, _entry)) = entry {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), request_id);
            true
        } else {
            false
        }
    }

    pub async fn cancel_all_requests(&self, error: Option<JSONRPCErrorError>) {
        let observation = codex_protocol::timing::observations::Span::start(
            "cancel_pending_requests", "", "", "all", serde_json::Value::Null);
        let entries = {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *request_id_to_callback).entries
        };

        let cancelled = entries.len();
        for entry in entries.into_values() {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), entry.request.id().clone());
            if let Some(error) = error.as_ref()
                && let Err(err) = entry.callback.send(Err(error.clone()))
            {
                let request_id = entry.request.id();
                warn!("could not notify callback for {request_id:?} due to: {err:?}");
            }
        }
        observation.finish("callbacks_removed", serde_json::json!({"count":cancelled}));
    }

    async fn take_request_callback_from_connection(
        &self,
        connection_id: ConnectionId,
        id: &RequestId,
    ) -> TakeCallbackResult {
        let mut request_id_to_callback = self
            .request_id_to_callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = request_id_to_callback.get(id) else {
            return TakeCallbackResult::Missing;
        };
        if !entry.delivered_connection_ids.contains(&connection_id)
            || entry.artifact_picker_expired()
        {
            return TakeCallbackResult::Unauthorized;
        }
        match request_id_to_callback.remove_entry(id) {
            Some((id, entry)) => TakeCallbackResult::Taken(id, Box::new(entry)),
            None => TakeCallbackResult::Missing,
        }
    }

    fn remove_request_callback_sync(
        &self,
        id: &RequestId,
    ) -> Option<(RequestId, PendingCallbackEntry)> {
        self.request_id_to_callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_entry(id)
    }


    pub async fn cancel_requests_for_thread(
        &self,
        thread_id: ThreadId,
        error: Option<JSONRPCErrorError>,
    ) {
        // Thread unload reaches this cleanup even when backpressure prevents publishing
        // ThreadClosed. Do not retain per-thread dedup state until connection shutdown.
        self.component_notification_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_thread(&thread_id.to_string());
        let entries = {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            request_id_to_callback.remove_thread(thread_id)
        };

        for entry in entries {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), entry.request.id().clone());
            if let Some(error) = error.as_ref()
                && let Err(err) = entry.callback.send(Err(error.clone()))
            {
                let request_id = entry.request.id();
                warn!("could not notify callback for {request_id:?} due to: {err:?}",);
            }
        }
    }

    pub async fn send_response<T>(&self, request_id: ConnectionRequestId, response: T)
    where
        T: Into<ClientResponsePayload>,
    {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    /// Enqueue without waiting for the requester route. The returned fence
    /// belongs to the resource owner, not the request dispatcher.
    pub async fn send_response_with_publication_fence<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
    ) -> Option<RoutePublicationFence>
    where
        T: Into<ClientResponsePayload>,
    {
        let (receipt, fence) = self.publication_fence(/*allow_filtering*/ false);
        let result = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                receipt,
                /*cutoff*/ None,
            )
            .await;
        matches!(result, Ok(true)).then_some(fence)
    }

    pub async fn send_response_with_thread_originator<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
        thread_originator: String,
    ) where
        T: Into<ClientResponsePayload>,
    {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                Some(thread_originator),
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    pub async fn send_response_as(
        &self,
        request_id: ConnectionRequestId,
        response: ClientResponsePayload,
    ) {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    /// Reserve response capacity, then prepare (without publishing) the
    /// subscription and routing changes. One delivery deadline owns both waits.
    pub async fn send_resume_response_with_commit<F, G>(
        &self,
        request_id: ConnectionRequestId,
        response: codex_app_server_protocol_types::ThreadResumeResponse,
        thread_originator: String,
        dynamic_tool_thread_id: Option<ThreadId>,
        prepare: impl std::future::Future<Output = std::result::Result<Option<F>, JSONRPCErrorError>>,
    ) -> bool
    where
        F: FnOnce() -> G,
    {
        let request_context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, request_context.as_ref()).await
            .filter(|route| route.initialized.load(Ordering::Acquire))
            .filter(|_| !self.delivery_shutdown.is_cancelled())
        else {
            self.finish_request_context(request_context.as_ref());
            return false;
        };
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let response = ClientResponsePayload::from(response);
        let serialization_start = Self::resume_serialization_start(true);
        let serialized = route.project_response(response, request_id.request_id.clone());
        let serialization_timing = serialization_start.map(|start| (start, codex_protocol::timing::process_monotonic_ns(), serialized.is_ok()));
        let (id, result, analytics_response) = match serialized {
            Ok(parts) => parts,
            Err(error) => {
                let _ = self.send_error_on_route(
                    request_context,
                    request_id,
                    internal_error(format!("failed to serialize response: {error}")),
                    Some(deadline),
                    route,
                ).await;
                return false;
            }
        };
        let mut outgoing_response = OutgoingResponse {
            id,
            result,
            retryable_history_page: false,
        };
        if route.remote_control && let Some(error) =
            codex_app_server_transport::remote_control_response_size_error(&mut outgoing_response)
        {
            let _ = self.send_error_on_route(request_context, request_id, error, Some(deadline), route).await;
            return false;
        }
        Self::record_resume_serialization(request_context.as_ref(), serialization_timing);
        let response_observation = Self::observe_local_resume_response(request_context.as_ref());
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: request_context.as_ref(),
            route: &route,
        };
        #[expect(
            clippy::await_holding_invalid_type,
            reason = "Retain staged subscription and active-route fences until the enqueue"
        )]
        let prepare_admission = async {
            let permit = self.sender.reserve().await?;
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            let subscription = prepare.await;
            // Retain the active -> dynamic owners order used by disconnect
            // and fresh calls, but do not mutate either owner during preparation.
            let active = self.active_connections.lock().await;
            if !route.is_current(active.get(&request_id.connection_id))
                || !route.initialized.load(Ordering::Acquire)
            {
                return Ok(None);
            }
            let owners = if matches!(&subscription, Ok(Some(_))) && dynamic_tool_thread_id.is_some() {
                Some(self.dynamic_tool_owners.lock().await)
            } else {
                None
            };
            Ok::<_, mpsc::error::SendError<()>>(Some((permit, subscription, active, owners)))
        };
        let admit = async {
            tokio::select! {
                biased;
                _ = self.delivery_shutdown.cancelled() => None,
                _ = route.failed.cancelled() => None,
                result = tokio::time::timeout_at(deadline, prepare_admission) => Some(result),
            }
        };
        let prepared = if let Some(context) = request_context.as_ref() {
            admit.instrument(context.span()).await
        } else {
            admit.await
        };
        let committed = match prepared {
            Some(Ok(Ok(Some((permit, subscription, active, mut owners)))))
                if tokio::time::Instant::now() < deadline
                    && route.initialized.load(Ordering::Acquire)
                    && !self.delivery_shutdown.is_cancelled()
                    && !route.failed.is_cancelled() =>
            {
                let (message, commit_guard) = match subscription {
                    Ok(Some(publish_subscription)) => {
                        if let (Some(thread_id), Some(owners)) =
                            (dynamic_tool_thread_id, owners.as_mut())
                        {
                            owners.insert(thread_id, request_id.connection_id);
                        }
                        (
                            Some(OutgoingMessage::Response(outgoing_response)),
                            Some(publish_subscription()),
                        )
                    }
                    Ok(None) => (None, None),
                    Err(error) => (
                        Some(OutgoingMessage::Error(OutgoingError { id: outgoing_response.id, error })),
                        None,
                    ),
                };
                let committed = commit_guard.is_some();
                if let Some(message) = message {
                    permit.send(OutgoingEnvelope::ToConnection {
                        connection_id: request_id.connection_id,
                        message,
                        write_complete_tx: None,
                    });
                    drop((commit_guard, owners, active));
                    if let Some(observation) = response_observation {
                        observation.finish(
                            if committed { "enqueued" } else { "error_enqueued" },
                            serde_json::Value::Null,
                        );
                    }
                }
                committed
            }
            outcome => {
                // Release any prepared guards and ingress capacity before
                // failing the exact route. No subscription was published.
                drop(outcome);
                if !self.delivery_shutdown.is_cancelled() && !route.failed.is_cancelled() {
                    let timed_out = tokio::time::Instant::now() >= deadline;
                    if timed_out || self.sender.is_closed() {
                        warn!(connection_id = ?request_id.connection_id, timed_out,
                            "failed to enqueue resume response");
                        self.fail_captured_delivery(request_id.connection_id, &route).await;
                    }
                }
                false
            }
        };
        if committed && let Some(response) = analytics_response {
            self.analytics_events_client
                .track_response_with_thread_originator(
                    request_id.connection_id.0,
                    request_id.request_id,
                    response,
                    thread_originator,
                );
        }
        delivery.finish();
        committed
    }

    fn resume_serialization_start(resume_response: bool) -> Option<u128> {
        (resume_response && codex_protocol::timing::observations::enabled())
            .then(codex_protocol::timing::process_monotonic_ns)
    }

    fn record_resume_serialization(
        context: Option<&RequestContext>,
        timing: Option<(u128, u128, bool)>,
    ) {
        if let (Some(operation), Some((start_ns, end_ns, encoded))) = (
            context.and_then(RequestContext::mobile_observation_id).filter(|id| id.starts_with("local:")),
            timing,
        ) {
            let _ = codex_protocol::timing::observations::record(
                "thread_resume_response_serialization", "", "", operation,
                serde_json::json!({
                    "start_ns": start_ns, "end_ns": end_ns, "encoded": encoded,
                    "boundary": "response_projection_not_transport_frame"
                }),
            );
        }
    }

    fn observe_local_resume_response(
        context: Option<&RequestContext>,
    ) -> Option<codex_protocol::timing::observations::Span> {
        context
            .and_then(RequestContext::mobile_observation_id)
            .filter(|id| id.starts_with("local:"))
            .map(|operation| {
                codex_protocol::timing::observations::Span::start(
                    "local_rpc_response",
                    "",
                    "",
                    operation,
                    serde_json::json!({"boundary": "resume_response_owner_not_peer_receipt"}),
                )
            })
    }

    fn track_response_payload(
        &self,
        request_id: &ConnectionRequestId,
        response: ClientResponsePayload,
        thread_originator: Option<String>,
    ) {
        match thread_originator {
            Some(thread_originator) => self.analytics_events_client.track_response_with_thread_originator(
                request_id.connection_id.0,
                request_id.request_id.clone(),
                response,
                thread_originator,
            ),
            None => self.analytics_events_client.track_response(
                request_id.connection_id.0,
                request_id.request_id.clone(),
                response,
            ),
        }
    }

    async fn send_response_as_inner(
        &self,
        request_id: ConnectionRequestId,
        response: impl Into<ClientResponsePayload>,
        thread_originator: Option<String>,
        receipt: Option<OutgoingWriteReceipt>,
        cutoff: Option<ResponseEnqueueCutoff>,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let connection_id = request_id.connection_id;
        let resource_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let (request_context, enqueue_deadline, route) = match cutoff {
            Some(cutoff) => (
                cutoff.context,
                resource_deadline.min(cutoff.deadline),
                cutoff.route,
            ),
            None => {
                let context = self.request_context(&request_id);
                let route = self.request_delivery_route(&request_id, context.as_ref()).await;
                (context, resource_deadline, route)
            }
        };
        // Initialize responses are valid before the route's initialized bit;
        // an absent or retired route is not.
        let Some(route) = route.filter(|route| !route.failed.is_cancelled())
            .filter(|_| !self.delivery_shutdown.is_cancelled())
        else {
            // Analytics consumes only the typed response summary, not the
            // transport projection. Preserve it for undeliverable results.
            self.track_response_payload(&request_id, response.into(), thread_originator);
            self.finish_request_context(request_context.as_ref());
            return Ok(false);
        };
        if tokio::time::Instant::now() >= enqueue_deadline {
            let delivery = TerminalRequestDelivery {
                outgoing: self,
                context: request_context.as_ref(),
                route: &route,
            };
            self.fail_captured_delivery(connection_id, &route).await;
            delivery.finish();
            return Err(ResponseEnqueueDeadlineExpired);
        }
        let response = response.into();
        let retryable_history_page = matches!(&response, ClientResponsePayload::ThreadTurnsList(_));
        let resume_response = matches!(&response, ClientResponsePayload::ThreadResume(_));
        let serialization_start = Self::resume_serialization_start(resume_response);
        let serialized = route.project_response(response, request_id.request_id.clone());
        let serialization_timing = serialization_start.map(|start| (start, codex_protocol::timing::process_monotonic_ns(), serialized.is_ok()));
        let serialized_response = serialized.map(|(id, result, response)| {
            if let Some(response) = response {
                self.track_response_payload(&request_id, response, thread_originator);
            }
            (id, result)
        });
        Self::record_resume_serialization(request_context.as_ref(), serialization_timing);
        let response_observation = resume_response
            .then(|| Self::observe_local_resume_response(request_context.as_ref()))
            .flatten();

        let enqueued = match serialized_response {
            Ok((id, result)) => {
                let outgoing_message = OutgoingMessage::Response(OutgoingResponse {
                    id,
                    result,
                    retryable_history_page,
                });
                self.send_outgoing_message_to_connection(
                    request_context,
                    connection_id,
                    outgoing_message,
                    receipt,
                    enqueue_deadline,
                    route,
                )
                .await?
            }
            Err(err) => {
                self.send_error_on_route(
                    request_context,
                    request_id,
                    internal_error(format!("failed to serialize response: {err}")),
                    Some(enqueue_deadline),
                    route,
                )
                .await?;
                false
            }
        };
        if let Some(observation) = response_observation {
            observation.finish("owner_returned_not_peer_receipt", serde_json::Value::Null);
        }
        Ok(enqueued)
    }

    pub async fn send_server_notification(&self, notification: ServerNotification) {
        self.send_server_notification_to_connections(&[], notification)
            .await;
    }

    pub async fn reserve_server_notification(&self) -> Option<ServerNotificationPermit> {
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let targets = self.broadcast_failure_targets().await;
        let permit = tokio::select! {
            biased;
            _ = self.delivery_shutdown.cancelled() => return None,
            result = tokio::time::timeout_at(deadline, self.notification_sender().clone().reserve_owned()) => {
                result.ok().and_then(std::result::Result::ok)
            }
        };
        match permit {
            Some(permit) if tokio::time::Instant::now() < deadline => {
                return Some(ServerNotificationPermit {
                    permit,
                    deadline,
                    targets,
                    shutdown: self.delivery_shutdown.clone(),
                });
            }
            permit => drop(permit),
        }
        warn!("server notification reservation failed or exceeded its budget");
        self.fail_captured_broadcast(targets).await;
        None
    }

    pub fn try_send_server_notification(&self, notification: ServerNotification) -> bool {
        tracing::trace!("app-server event: {notification}");
        if let Err(err) = self
            .notification_sender()
            .try_send(OutgoingEnvelope::Broadcast {
                message: OutgoingMessage::AppServerNotification(notification),
            })
        {
            warn!("failed to enqueue server notification to client: {err:?}");
            return false;
        }
        true
    }

    /// Reserve notification capacity while a resource owner independently drains
    /// its pipes. Keep this future in that owner's select loop, never await it
    /// instead of draining; unadmitted bytes belong in the terminal suffix.
    pub async fn reserve_server_notification_capacity<'a>(
        &'a self,
        cancellation: &CancellationToken,
    ) -> Option<mpsc::Permit<'a, OutgoingEnvelope>> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            _ = self.delivery_shutdown.cancelled() => None,
            permit = self.notification_sender().reserve() => permit.ok(),
        }
    }

    /// Settle terminal broadcast admission within a caller's existing deadline.
    /// The caller can hold generation custody until this returns. A failed
    /// admission only retires routes captured before the send. The returned
    /// outcome distinguishes an expired attempt with no route snapshot.
    pub async fn send_terminal_broadcast_until(
        &self,
        notification: ServerNotification,
        deadline: tokio::time::Instant,
    ) -> TerminalBroadcastOutcome {
        tracing::trace!(targeted_connections = 0, "app-server event: {notification}");
        let observation = notification_route_observation(&[], &notification);
        let mut failure_targets = None;
        let failure = tokio::select! {
            biased;
            _ = self.delivery_shutdown.cancelled() => Some("delivery shutdown"),
            _ = tokio::time::sleep_until(deadline) => Some("notification admission timed out"),
            failure = async {
                failure_targets = Some(self.broadcast_failure_targets().await);
                let Ok(permit) = self.notification_sender().reserve().await else {
                    return Some("notification lane closed");
                };
                if self.delivery_shutdown.is_cancelled() {
                    return Some("delivery shutdown");
                }
                if tokio::time::Instant::now() >= deadline {
                    return Some("notification admission timed out");
                }
                permit.send(OutgoingEnvelope::Broadcast {
                    message: OutgoingMessage::AppServerNotification(notification),
                });
                None
            } => failure,
        };
        let outcome = if let Some(reason) = failure {
            let route_snapshot_available = failure_targets.is_some();
            warn!(reason, route_snapshot_available, "failed to enqueue terminal broadcast");
            if reason == "delivery shutdown" {
                TerminalBroadcastOutcome::Shutdown
            } else if let Some(targets) = failure_targets {
                // Do not acquire another lock after the caller's deadline.
                for (_, route) in targets {
                    route.fail();
                }
                TerminalBroadcastOutcome::FailedWithRouteSnapshot
            } else {
                TerminalBroadcastOutcome::FailedBeforeRouteSnapshot
            }
        } else {
            TerminalBroadcastOutcome::Enqueued
        };
        if let Some(observation) = observation {
            observation.finish(
                if failure.is_none() { "enqueued" } else { "delivery_failed" },
                serde_json::json!({"broadcast":true}),
            );
        }
        outcome
    }

    // Keep the timed fanout state out of callers that dispatch many notification variants.
    // Only allocation is eager; tracing, deadlines, locks and delivery still begin on poll.
    pub fn send_server_notification_to_connections<'a>(
        &'a self,
        connection_ids: &'a [ConnectionId],
        notification: ServerNotification,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            tracing::trace!(
                targeted_connections = connection_ids.len(),
                "app-server event: {notification}"
            );
            let observation = notification_route_observation(connection_ids, &notification);
            let outgoing_message = OutgoingMessage::AppServerNotification(notification);
            let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
            if connection_ids.is_empty() {
                let targets = self.broadcast_failure_targets().await;
                let permit = tokio::select! {
                    biased;
                    _ = self.delivery_shutdown.cancelled() => None,
                    result = tokio::time::timeout_at(delivery_deadline, self.notification_sender().reserve()) => {
                        result.ok().and_then(std::result::Result::ok)
                    }
                };
                let sent = if let Some(permit) = permit
                    && !self.delivery_shutdown.is_cancelled()
                    && tokio::time::Instant::now() < delivery_deadline
                {
                    permit.send(OutgoingEnvelope::Broadcast { message: outgoing_message });
                    true
                } else {
                    false
                };
                if !sent && !self.delivery_shutdown.is_cancelled() {
                    warn!("server notification delivery failed or exceeded its budget");
                    self.fail_captured_broadcast(targets).await;
                }
                if let Some(observation) = observation {
                    observation.finish(
                        if sent { "enqueued" } else { "delivery_failed" },
                        serde_json::json!({"broadcast":true}),
                    );
                }
                return;
            }
            let mut seen = HashSet::new();
            let targets = {
                let active = self.active_connections.lock().await;
                connection_ids.iter().filter_map(|&id| {
                    if !seen.insert(id) {
                        return None;
                    }
                    let route = active.get(&id)?;
                    (!route.delivery_failure.is_cancelled()).then(|| (id, route.delivery_route()))
                }).collect::<Vec<_>>()
            };
            let target_count = targets.len();
            let mut outgoing_message = Some(outgoing_message);
            let mut delivered = 0;
            for (index, (connection_id, route)) in targets.into_iter().enumerate() {
                let outcome = self.enqueue_targeted_notification(
                    connection_id, &route, delivery_deadline, None, None,
                    || clone_or_take_last(&mut outgoing_message, index + 1 == target_count),
                ).await;
                if outcome == NotificationEnqueue::Enqueued {
                    delivered += 1;
                }
            }
            if let Some(observation) = observation {
                observation.finish(
                    if delivered == seen.len() { "enqueued" } else { "delivery_failed" },
                    serde_json::json!({"enqueued":delivered, "expected":seen.len()}),
                );
            }
        })
    }

    /// Enqueues one resource-owned notification without allowing transport
    /// backpressure to own the resource's lifetime.
    pub async fn send_server_notification_to_connection_bounded(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
    ) -> bool {
        self.enqueue_server_notification_bounded(connection_id, notification, cancellation, None)
            .await
    }

    /// A later fence on this same notification lane also covers earlier
    /// admissions, including notifications intentionally filtered by the route.
    pub async fn send_server_notification_with_publication_fence(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
    ) -> Option<RoutePublicationFence> {
        let (receipt, fence) = self.publication_fence(/*allow_filtering*/ true);
        self.enqueue_server_notification_bounded(connection_id, notification, cancellation, receipt)
            .await
            .then_some(fence)
    }

    async fn enqueue_server_notification_bounded(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
        receipt: Option<OutgoingWriteReceipt>,
    ) -> bool {
        tracing::trace!(?connection_id, "app-server bounded event: {notification}");
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let Some(route) = self.delivery_route(connection_id).await else {
            return false;
        };
        self.enqueue_targeted_notification(
            connection_id, &route, deadline, Some(cancellation), receipt,
            || Some(OutgoingMessage::AppServerNotification(notification)),
        ).await == NotificationEnqueue::Enqueued
    }

    async fn enqueue_targeted_notification(
        &self,
        connection_id: ConnectionId,
        route: &DeliveryRoute,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
        receipt: Option<OutgoingWriteReceipt>,
        make_message: impl FnOnce() -> Option<OutgoingMessage>,
    ) -> NotificationEnqueue {
        let publish = async {
            let Ok(permit) = self.notification_sender().reserve().await else {
                return NotificationEnqueue::LaneClosed;
            };
            if route.failed.is_cancelled() {
                return NotificationEnqueue::RouteClosed;
            }
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return NotificationEnqueue::Cancelled;
            }
            if self.delivery_shutdown.is_cancelled() {
                return NotificationEnqueue::Shutdown;
            }
            if tokio::time::Instant::now() >= deadline {
                return NotificationEnqueue::Deadline;
            }
            let Some(message) = make_message() else {
                return NotificationEnqueue::LaneClosed;
            };

            // Revalidate the captured route after projection without keeping a
            // reserved slot indefinitely while the active-route fence is busy.
            let active = self.active_connections.lock().await;
            if !route.is_current(active.get(&connection_id)) {
                return NotificationEnqueue::RouteClosed;
            }
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return NotificationEnqueue::Cancelled;
            }
            if self.delivery_shutdown.is_cancelled() {
                return NotificationEnqueue::Shutdown;
            }
            if tokio::time::Instant::now() >= deadline {
                return NotificationEnqueue::Deadline;
            }
            permit.send(OutgoingEnvelope::ToConnection {
                connection_id,
                message,
                write_complete_tx: receipt,
            });
            NotificationEnqueue::Enqueued
        };
        let delivery = async {
            let outcome = tokio::time::timeout_at(deadline, publish)
                .await
                .unwrap_or(NotificationEnqueue::Deadline);
            if matches!(outcome, NotificationEnqueue::LaneClosed | NotificationEnqueue::Deadline) {
                // The capacity permit is already released. Cancellation still
                // outranks retiring the exact route for failed admission.
                let active = self.active_connections.lock().await;
                if !route.is_current(active.get(&connection_id)) {
                    return NotificationEnqueue::RouteClosed;
                }
                if cancellation.is_some_and(CancellationToken::is_cancelled) {
                    return NotificationEnqueue::Cancelled;
                }
                if self.delivery_shutdown.is_cancelled() {
                    return NotificationEnqueue::Shutdown;
                }
                warn!(?connection_id, ?outcome, "failed to enqueue targeted notification");
                route.fail();
            }
            outcome
        };
        tokio::select! {
            biased;
            _ = route.failed.cancelled() => NotificationEnqueue::RouteClosed,
            _ = async {
                match cancellation {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            } => NotificationEnqueue::Cancelled,
            _ = self.delivery_shutdown.cancelled() => NotificationEnqueue::Shutdown,
            outcome = delivery => outcome,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_turn_completed_with_receipts(
        &self,
        thread_id: ThreadId,
        turn_id: String,
        target_connection_ids: Vec<ConnectionId>,
        origin_connection_id: Option<ConnectionId>,
        core_completed_at: Option<Instant>,
        notification: ServerNotification,
    ) {
        tracing::trace!(
            targeted_connections = target_connection_ids.len(),
            "app-server terminal event: {notification}"
        );
        let dispatch_started = Instant::now();
        let emission = codex_protocol::timing::observations::enabled().then(|| {
            codex_protocol::timing::observations::Span::start(
                "terminal_emission",
                &thread_id.to_string(),
                &turn_id,
                &turn_id,
                serde_json::json!({
                    "scope":"one_terminal_dispatch_not_client_receipt",
                    "actual_targets":target_connection_ids.len(),
                    "targets":target_connection_ids.iter().take(8192).map(|id| id.0).collect::<Vec<_>>(),
                    "targets_complete":target_connection_ids.len() <= 8192,
                    "origin_connection":origin_connection_id.map(|id| id.0),
                    "status":match &notification {
                        ServerNotification::TurnCompleted(completed) => Some(&completed.turn.status),
                        _ => None,
                    },
                }),
            )
        });
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            %thread_id, %turn_id, phase = "server_notification_dispatch_started",
            at_unix_ms = chrono::Utc::now().timestamp_millis(), clock = "unix_wall_ms",
            "task boundary observation");
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let receipt_deadline = tokio::time::Instant::now() + TURN_DELIVERY_RECEIPT_TIMEOUT;
        let targets = {
            let active = self.active_connections.lock().await;
            target_connection_ids.iter().map(|&id| {
                let route = active.get(&id).filter(|route| !route.delivery_failure.is_cancelled());
                (id, route.map(ActiveConnection::delivery_route))
            }).collect::<Vec<_>>()
        };
        let last_route = targets.iter().rposition(|(_, route)| route.is_some());
        let mut outgoing_message = Some(OutgoingMessage::AppServerNotification(notification));
        let mut receipts = Vec::with_capacity(targets.len());

        for (index, (connection_id, route)) in targets.into_iter().enumerate() {
            let (write_complete_tx, write_complete_rx) = oneshot::channel();
            let (filtered_tx, filtered_rx) = oneshot::channel();
            let outcome = if let Some(route) = route {
                self.enqueue_targeted_notification(
                    connection_id,
                    &route,
                    delivery_deadline,
                    None,
                    Some(OutgoingWriteReceipt {
                        writer: write_complete_tx,
                        filtered: Some(filtered_tx),
                    }),
                    || clone_or_take_last(&mut outgoing_message, Some(index) == last_route),
                ).await
            } else {
                NotificationEnqueue::RouteClosed
            };
            let immediate_outcome = outcome.turn_outcome();
            receipts.push(PendingTurnDeliveryReceipt {
                connection_id,
                receiver: immediate_outcome.is_none().then_some(write_complete_rx),
                filtered: immediate_outcome.is_none().then_some(filtered_rx),
                immediate_outcome,
            });
        }

        if receipts.is_empty() {
            if let Some(emission) = emission {
                emission.finish("no_targets", serde_json::Value::Null);
            }
            self.analytics_events_client
                .track_turn_delivery(aggregate_turn_delivery(
                    thread_id,
                    turn_id,
                    origin_connection_id,
                    Vec::new(),
                ));
            return;
        }

        let accepting = self.delivery_accepting.lock().await;
        if *accepting {
            let analytics_events_client = self.analytics_events_client.clone();
            let delivery_shutdown = self.delivery_shutdown.clone();
            self.delivery_tasks.spawn(async move {
                let outcomes = collect_turn_delivery_outcomes(
                    receipts,
                    dispatch_started,
                    receipt_deadline,
                    core_completed_at,
                    delivery_shutdown,
                )
                .await;
                if let Some(emission) = emission {
                    emission.finish(
                        "writer_observation_complete",
                        serde_json::json!({
                            "actual_outcomes":outcomes.len(),
                            "outcomes":outcomes.iter().take(8192).map(|outcome| serde_json::json!({
                                "connection_id":outcome.connection_id.0,
                                "outcome":format!("{:?}", outcome.kind)
                            })).collect::<Vec<_>>(),
                        }),
                    );
                }
                analytics_events_client.track_turn_delivery(aggregate_turn_delivery(
                    thread_id,
                    turn_id,
                    origin_connection_id,
                    outcomes,
                ));
            });
            return;
        }
        drop(accepting);

        if let Some(emission) = emission {
            emission.finish("shutdown_not_accepting_receipts", serde_json::Value::Null);
        }

        let outcomes = receipts
            .into_iter()
            .map(|receipt| TurnDeliveryOutcome {
                connection_id: receipt.connection_id,
                kind: receipt
                    .immediate_outcome
                    .unwrap_or(TurnDeliveryOutcomeKind::ShutdownCancelled),
                successful_elapsed_ms: None,
                post_core_delivery_latency_ms: None,
            })
            .collect();
        self.analytics_events_client
            .track_turn_delivery(aggregate_turn_delivery(
                thread_id,
                turn_id,
                origin_connection_id,
                outcomes,
            ));
    }

    /// The host owns the shared deadline and force signal. Do not start an
    /// earlier independent grace that discards a healthy pending write receipt.
    pub async fn settle_delivery_tasks(&self) {
        {
            let mut accepting = self.delivery_accepting.lock().await;
            *accepting = false;
            self.delivery_tasks.close();
        }
        self.delivery_tasks.wait().await;
    }



    pub async fn send_error(
        &self,
        request_id: ConnectionRequestId,
        error: impl Into<JSONRPCErrorError>,
    ) {
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let request_context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, request_context.as_ref()).await else {
            self.finish_request_context(request_context.as_ref());
            return;
        };
        let _ = self
            .send_error_on_route(request_context, request_id, error.into(), Some(deadline), route)
            .await;
    }

    /// Rejections retain their ID and lease without occupying shared ingress.
    /// Exhaustion fails the route instead of creating unbounded delivery tasks.
    pub async fn queue_error(
        self: &Arc<Self>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
    ) {
        let context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, context.as_ref()).await else {
            self.finish_request_context(context.as_ref());
            return;
        };
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: context.as_ref(),
            route: &route,
        };
        let Ok(slot) = Arc::clone(&self.rejection_slots).try_acquire_owned() else {
            self.fail_captured_delivery(request_id.connection_id, &route).await;
            delivery.finish();
            return;
        };
        {
            // Spawn under the admission lock so settlement cannot miss this task.
            let accepting = self.delivery_accepting.lock().await;
            if *accepting {
                let outgoing = Arc::clone(self);
                let context = context.clone();
                let route = route.clone();
                self.delivery_tasks.spawn(async move {
                    let _slot = slot;
                    // Keep registration until terminal admission/failure, so a second
                    // envelope cannot claim this ID while delivery is still pending.
                    tokio::select! {
                        biased;
                        _ = route.failed.cancelled() => {}
                        _ = outgoing.send_error_on_route(context.clone(), request_id, error, None, route.clone()) => {}
                    }
                    outgoing.finish_request_context(context.as_ref());
                });
                delivery.transfer();
                return;
            }
        }
        self.fail_captured_delivery(request_id.connection_id, &route).await;
        delivery.finish();
    }

    /// Claim a rejected envelope too: otherwise an oversized duplicate could
    /// publish a same-ID error while the original request still owns that ID.
    pub async fn send_unregistered_error(
        self: &Arc<Self>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
    ) {
        let context = RequestContext::new(request_id.clone(), tracing::Span::none(), None);
        if self.register_request_context(context).await {
            self.queue_error(request_id, error).await;
        } else {
            self.fail_connection_delivery(request_id.connection_id)
                .await;
        }
    }

    pub async fn send_result<T, E>(
        &self,
        request_id: ConnectionRequestId,
        result: std::result::Result<T, E>,
    ) where
        T: Into<ClientResponsePayload>,
        E: Into<JSONRPCErrorError>,
    {
        match result {
            Ok(response) => {
                self.send_response(request_id, response).await;
            }
            Err(error) => self.send_error(request_id, error).await,
        }
    }

    async fn send_error_on_route(
        &self,
        request_context: Option<RequestContext>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        enqueue_deadline: Option<tokio::time::Instant>,
        route: DeliveryRoute,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let resource_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let outgoing_message = OutgoingMessage::Error(OutgoingError {
            id: request_id.request_id,
            error,
        });
        self.send_outgoing_message_to_connection(
            request_context,
            request_id.connection_id,
            outgoing_message,
            None,
            enqueue_deadline.map_or(resource_deadline, |deadline| deadline.min(resource_deadline)),
            route,
        )
        .await
    }

    async fn send_outgoing_message_to_connection(
        &self,
        request_context: Option<RequestContext>,
        connection_id: ConnectionId,
        message: OutgoingMessage,
        receipt: Option<OutgoingWriteReceipt>,
        enqueue_deadline: tokio::time::Instant,
        route: DeliveryRoute,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: request_context.as_ref(),
            route: &route,
        };
        if route.failed.is_cancelled() || self.delivery_shutdown.is_cancelled() {
            delivery.finish();
            return Ok(false);
        }
        let message = match message {
            OutgoingMessage::Response(mut response) if route.remote_control => {
                match codex_app_server_transport::remote_control_response_size_error(&mut response) {
                    Some(error) => OutgoingMessage::Error(OutgoingError { id: response.id, error }),
                    None => OutgoingMessage::Response(response),
                }
            }
            message => message,
        };
        let message_kind = if let OutgoingMessage::Error(error) = &message {
            if let Some(context) = request_context.as_ref() {
                let reason: String = error.error.message.chars().take(200).collect();
                tracing::info!(target: "codex_request_outcome", parent: &context.span,
                    outcome = "error", code = error.error.code, elapsed_ms = context.elapsed_ms(), %reason,
                    "app-server request settled");
            }
            "error"
        } else {
            "response"
        };
        let request_span = request_context.as_ref().map(RequestContext::span);
        if let Some(span) = request_span.as_ref() {
            match &message {
                OutgoingMessage::Response(_) => {
                    span.record("app_server.outcome", "success");
                }
                OutgoingMessage::Error(error) => {
                    span.record("app_server.outcome", "error");
                    span.record("rpc.jsonrpc.error_code", error.error.code);
                    span.record("error.type", "jsonrpc");
                    span.record("otel.status_code", "ERROR");
                }
                _ => {}
            }
        }
        let envelope = OutgoingEnvelope::ToConnection {
            connection_id,
            message,
            write_complete_tx: receipt,
        };
        let send = async {
            if tokio::time::Instant::now() >= enqueue_deadline {
                return Err(ResponseEnqueueDeadlineExpired);
            }
            let Ok(permit) = self.sender.reserve().await else {
                return Ok(Some(false));
            };
            let active = self.active_connections.lock().await;
            if !route.is_current(active.get(&connection_id)) || self.delivery_shutdown.is_cancelled() {
                return Ok(None);
            }
            // Tokio can poll a ready inner future after expiry. Recheck at
            // the queue commit, even when there is no caller-provided deadline.
            if tokio::time::Instant::now() >= enqueue_deadline {
                return Err(ResponseEnqueueDeadlineExpired);
            }
            permit.send(envelope);
            Ok(Some(true))
        };
        let send = async {
            tokio::select! {
                biased;
                _ = route.failed.cancelled() => Ok(None),
                _ = self.delivery_shutdown.cancelled() => Ok(None),
                result = tokio::time::timeout_at(enqueue_deadline, send) => {
                    result.unwrap_or(Err(ResponseEnqueueDeadlineExpired))
                }
            }
        };
        let send_result = if let Some(span) = request_span.as_ref() {
            send.instrument(span.clone()).await
        } else {
            send.await
        };
        if let Some(span) = request_span.as_ref() {
            span.record(
                "app_server.delivery_outcome",
                match send_result {
                    Ok(Some(true)) => "enqueued",
                    Ok(Some(false)) => "closed",
                    Err(_) => "timeout",
                    Ok(None) => "cancelled",
                },
            );
        }

        let enqueued = matches!(send_result, Ok(Some(true)));
        if matches!(send_result, Ok(Some(false)) | Err(_)) {
            self.fail_captured_delivery(connection_id, &route).await;
        }
        if message_kind == "response"
            && let Some(context) = request_context.as_ref()
            && context.received.elapsed() >= SLOW_REQUEST
        {
            tracing::info!(target: "codex_request_outcome", parent: &context.span,
                outcome = "ok", elapsed_ms = context.elapsed_ms(), enqueued,
                "app-server request settled");
        }
        // Keep the exact claim through either admission or route failure.
        delivery.finish();
        match send_result {
            Ok(Some(false)) => warn!(?connection_id, "output lane closed while enqueueing {message_kind}"),
            Err(_) => warn!(?connection_id, "timed out enqueueing {message_kind}"),
            _ => {}
        }
        send_result.map(|result| result == Some(true))
    }
}

fn notification_route_observation(
    connection_ids: &[ConnectionId],
    notification: &ServerNotification,
) -> Option<codex_protocol::timing::observations::Span> {
    codex_protocol::timing::observations::enabled().then(|| {
        let (thread, turn, output, source) = match notification {
            ServerNotification::AgentMessageDelta(delta) => (
                delta.thread_id.as_str(),
                delta.turn_id.as_str(),
                delta.item_id.as_str(),
                delta.source_occurrence.as_deref(),
            ),
            _ => ("", "", "", None),
        };
        codex_protocol::timing::observations::Span::start(
            "notification_route",
            thread,
            turn,
            output,
            serde_json::json!({
                "target_connections":connection_ids.iter().map(|id| id.0).collect::<Vec<_>>(),
                "broadcast":connection_ids.is_empty(),
                "source_occurrence":source,
            }),
        )
    })
}

async fn collect_turn_delivery_outcomes(
    receipts: Vec<PendingTurnDeliveryReceipt>,
    dispatch_started: Instant,
    receipt_deadline: tokio::time::Instant,
    core_completed_at: Option<Instant>,
    delivery_shutdown: CancellationToken,
) -> Vec<TurnDeliveryOutcome> {
    let mut pending = FuturesUnordered::new();
    for receipt in receipts {
        let delivery_shutdown = delivery_shutdown.clone();
        pending.push(async move {
            if let Some(kind) = receipt.immediate_outcome {
                return TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                };
            }
            let Some(receiver) = receipt.receiver else {
                return TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Failure,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                };
            };
            // A filter acknowledgement is distinct from a writer timestamp.
            // Dropping the optional filter sender on the ordinary write path
            // must not turn a still-pending physical write into a failure.
            let receiver = async move {
                let mut receiver = receiver;
                if let Some(filtered) = receipt.filtered {
                    tokio::select! {
                        biased;
                        result = filtered => {
                            if result.is_ok() {
                                return Ok(None);
                            }
                        }
                        result = &mut receiver => return result.map(Some),
                    }
                }
                receiver.await.map(Some)
            };
            let receipt_result = tokio::select! {
                biased;
                result = tokio::time::timeout_at(receipt_deadline, receiver) => Some(result),
                _ = delivery_shutdown.cancelled() => None,
            };
            match receipt_result {
                Some(Ok(Ok(Some(delivered_at)))) => {
                    let successful_elapsed_ms = u64::try_from(
                        delivered_at
                            .saturating_duration_since(dispatch_started)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX);
                    TurnDeliveryOutcome {
                        connection_id: receipt.connection_id,
                        kind: TurnDeliveryOutcomeKind::Success,
                        successful_elapsed_ms: Some(successful_elapsed_ms),
                        post_core_delivery_latency_ms: core_completed_at
                            .and_then(|completed_at| {
                                delivered_at.checked_duration_since(completed_at)
                            })
                            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
                    }
                }
                Some(Ok(Ok(None))) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Filtered,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                Some(Ok(Err(_))) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Failure,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                Some(Err(_)) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Timeout,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                None => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::ShutdownCancelled,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
            }
        });
    }

    let mut outcomes = Vec::with_capacity(pending.len());
    while let Some(outcome) = pending.next().await {
        outcomes.push(outcome);
    }
    outcomes
}

fn aggregate_turn_delivery(
    thread_id: ThreadId,
    turn_id: String,
    origin_connection_id: Option<ConnectionId>,
    outcomes: Vec<TurnDeliveryOutcome>,
) -> TurnDeliveryFact {
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record("terminal_writer_receipts",
            &thread_id.to_string(), &turn_id, &turn_id, serde_json::json!({
                "boundary":"transport_writer_flush_not_client_or_paint",
                "origin_connection":origin_connection_id.map(|id| id.0),
                "outcomes":outcomes.iter().map(|outcome| serde_json::json!({
                    "connection_id":outcome.connection_id.0, "outcome":format!("{:?}", outcome.kind),
                    "dispatch_elapsed_ms":outcome.successful_elapsed_ms,
                    "post_core_ms":outcome.post_core_delivery_latency_ms})).collect::<Vec<_>>()}));
    }
    let origin_outcome = origin_connection_id.and_then(|origin| {
        outcomes
            .iter()
            .find(|outcome| outcome.connection_id == origin)
    });
    let origin_target_present = origin_outcome.is_some();
    let origin_delivery_status = match origin_outcome.map(|outcome| outcome.kind) {
        None => TurnDeliveryStatus::NotTargeted,
        Some(TurnDeliveryOutcomeKind::Success) => TurnDeliveryStatus::Success,
        Some(TurnDeliveryOutcomeKind::Filtered) => TurnDeliveryStatus::Filtered,
        Some(TurnDeliveryOutcomeKind::Failure) => TurnDeliveryStatus::Failure,
        Some(TurnDeliveryOutcomeKind::Timeout) => TurnDeliveryStatus::Timeout,
        Some(TurnDeliveryOutcomeKind::ShutdownCancelled) => TurnDeliveryStatus::ShutdownCancelled,
    };
    let success_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Success)
        .count();
    let failure_count = outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome.kind,
                TurnDeliveryOutcomeKind::Failure | TurnDeliveryOutcomeKind::ShutdownCancelled
            )
        })
        .count();
    let filtered_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Filtered)
        .count();
    let timeout_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Timeout)
        .count();
    let shutdown_cancelled_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::ShutdownCancelled)
        .count();
    let first_successful_elapsed_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.successful_elapsed_ms)
        .min();
    let last_successful_elapsed_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.successful_elapsed_ms)
        .max();
    let first_post_core_delivery_latency_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.post_core_delivery_latency_ms)
        .min();
    let last_post_core_delivery_latency_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.post_core_delivery_latency_ms)
        .max();

    // These are transport-writer receipts, NOT acknowledgements from the
    // client or an independent correctness oracle. Success timestamps are
    // dispatch-relative, not the later receipt-collection wall time.
    tracing::info!(target: "codex_task_observation", schema_version = 1,
        %thread_id, %turn_id, phase = "server_notification_receipts_collected",
        endpoint = "transport_writer_flush", client_visible = false,
        origin_status = ?origin_delivery_status,
        origin_dispatch_elapsed_ms = origin_outcome.and_then(|outcome| outcome.successful_elapsed_ms),
        first_dispatch_elapsed_ms = first_successful_elapsed_ms,
        last_dispatch_elapsed_ms = last_successful_elapsed_ms,
        success_count, failure_count, timeout_count, filtered_count,
        "task boundary observation");

    TurnDeliveryFact {
        thread_id: thread_id.to_string(),
        turn_id,
        target_count: count_u32(outcomes.len()),
        success_count: count_u32(success_count),
        filtered_count: count_u32(filtered_count),
        failure_count: count_u32(failure_count),
        timeout_count: count_u32(timeout_count),
        shutdown_cancelled_count: count_u32(shutdown_cancelled_count),
        origin_target_present,
        origin_delivery_status,
        origin_successful_elapsed_ms: origin_outcome
            .and_then(|outcome| outcome.successful_elapsed_ms),
        first_successful_elapsed_ms,
        last_successful_elapsed_ms,
        first_post_core_delivery_latency_ms,
        last_post_core_delivery_latency_ms,
    }
}

fn count_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

fn clone_or_take_last<T: Clone>(value: &mut Option<T>, is_last: bool) -> Option<T> {
    if is_last {
        value.take()
    } else {
        value.as_ref().cloned()
    }
}

fn now_unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or_default()
}

