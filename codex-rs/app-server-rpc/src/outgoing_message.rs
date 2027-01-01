//! The outgoing message sender with its request context.

mod client_requests;
mod component_notifications;
mod connection_routes;
mod dynamic_tool_owners;
mod notifications;
mod publication_fence;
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
use std::sync::atomic::AtomicI64;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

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
pub use codex_app_server_transport::ResponseBody;
pub use publication_fence::OutgoingWriteReceipt;
pub use publication_fence::RoutePublicationFence;
use connection_routes::ActiveConnection;
use connection_routes::DeliveryRoute;
use dynamic_tool_owners::DynamicToolOwners;
use dynamic_tool_owners::remove_index_value;

/// Marks the observation id of a request from a local client; ids without it are mobile.
pub const LOCAL_OPERATION_PREFIX: &str = "local:";

pub type ClientRequestResult = std::result::Result<Result, JSONRPCErrorError>;

pub const RESOURCE_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
const EMBEDDED_DELIVERY_PATIENCE: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Reserve output capacity before locking mutable state. Sending a freshly
/// captured notification through this permit is synchronous, so publication
/// cannot race a later state transition while waiting for backpressure.
pub struct ServerNotificationPermit {
    permit: mpsc::OwnedPermit<OutgoingEnvelope>,
    deadline: tokio::time::Instant,
    targets: Vec<(ConnectionId, DeliveryRoute)>,
    shutdown: CancellationToken,
}

fn app_server_event(notification: &impl std::fmt::Display) -> String {
    format!("app-server event: {notification}")
}

impl ServerNotificationPermit {
    pub fn send(self, notification: ServerNotification) {
        tracing::trace!("{}", app_server_event(&notification));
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

#[derive(Clone)]
pub struct ThreadScopedOutgoingMessageSender {
    outgoing: Arc<OutgoingMessageSender>,
    connection_ids: Arc<Vec<ConnectionId>>,
    experimental_api_connection_ids: Arc<Vec<ConnectionId>>,
    thread_id: ThreadId,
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

    /// When a notification that finds no room gives up on its client. The client of the embedded
    /// server may pause for as long as its user holds the output, so there only the end of the
    /// client or of the server stops the wait.
    pub(crate) fn delivery_deadline(&self) -> tokio::time::Instant {
        let patience = if self.has_separate_notification_lane() {
            EMBEDDED_DELIVERY_PATIENCE
        } else {
            RESOURCE_DELIVERY_TIMEOUT
        };
        tokio::time::Instant::now() + patience
    }

    pub fn has_separate_notification_lane(&self) -> bool {
        self.notification_sender.is_some()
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
