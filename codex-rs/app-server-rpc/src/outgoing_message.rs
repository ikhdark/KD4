mod component_notifications;
mod notifications;
mod responses;
mod server_requests;
mod turn_delivery;

use self::component_notifications::ComponentNotificationCache;
use self::server_requests::PendingCallbackRegistration;
use self::server_requests::PendingCallbackRegistry;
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

use codex_analytics::AnalyticsEventsClient;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_app_server_protocol_types::ServerNotification;
use codex_otel::span_w3c_trace_context;
use codex_protocol::ThreadId;
use codex_protocol::protocol::W3cTraceContext;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Span;
use tracing::warn;

pub use crate::server_request_error::client_request_unavailable;
pub use codex_app_server_transport::ConnectionId;
pub use codex_app_server_transport::OutgoingError;
pub use codex_app_server_transport::OutgoingMessage;
pub use codex_app_server_transport::OutgoingResponse;
pub use codex_app_server_transport::QueuedOutgoingMessage;


pub type ClientRequestResult = std::result::Result<Result, JSONRPCErrorError>;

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

impl DeliveryRoute {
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

#[derive(Clone)]
pub struct ThreadScopedOutgoingMessageSender {
    outgoing: Arc<OutgoingMessageSender>,
    connection_ids: Arc<Vec<ConnectionId>>,
    experimental_api_connection_ids: Arc<Vec<ConnectionId>>,
    thread_id: ThreadId,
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

/// Owning response receiver. Dropping it before settlement removes the callback
/// and its replay authority without requiring the originating runtime to be alive.
pub struct PendingClientRequest {
    // Drop this before the receiver, so an abandoned callback is removed first.
    _registration: Option<PendingCallbackRegistration>,
    receiver: oneshot::Receiver<ClientRequestResult>,
}

impl Future for PendingClientRequest {
    type Output = std::result::Result<ClientRequestResult, oneshot::error::RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().receiver).poll(cx)
    }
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

impl ThreadScopedOutgoingMessageSender {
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
}

fn clone_or_take_last<T: Clone>(value: &mut Option<T>, is_last: bool) -> Option<T> {
    if is_last {
        value.take()
    } else {
        value.as_ref().cloned()
    }
}
