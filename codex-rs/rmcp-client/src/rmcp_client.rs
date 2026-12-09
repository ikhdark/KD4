use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_api::SharedAuthProvider;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::McpServerEnvVar;
use codex_exec_server::HttpClient;
use futures::FutureExt;
use futures::future::BoxFuture;
use http::HeaderMap;
use http::header::AUTHORIZATION;
use oauth2::TokenResponse;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResult;
use rmcp::model::CancelledNotification;
use rmcp::model::CancelledNotificationParam;
use rmcp::model::ClientNotification;
use rmcp::model::ClientRequest;
use rmcp::model::CustomNotification;
use rmcp::model::CustomRequest;
use rmcp::model::ElicitRequestParams;
use rmcp::model::ElicitResult;
use rmcp::model::ElicitationAction;
use rmcp::model::Extensions;
use rmcp::model::InitializeRequestParams;
use rmcp::model::InitializeResult;
use rmcp::model::ListResourceTemplatesRequest;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesRequest;
use rmcp::model::ListResourcesResult;
use rmcp::model::ListToolsRequest;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::PingRequest;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::ReadResourceRequest;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestId;
use rmcp::model::RequestMetaObject;
use rmcp::model::RequestParamsMeta;
use rmcp::model::ServerResult;
use rmcp::model::Tool;
use rmcp::service::ClientCacheConfig;
use rmcp::service::RoleClient;
use rmcp::service::RunningService;
use rmcp::service::{self};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::AuthClient;
use rmcp::transport::auth::AuthError;
use rmcp::transport::auth::AuthorizationManager;
use rmcp::transport::auth::CredentialStore;
use rmcp::transport::auth::InMemoryCredentialStore;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio::time;
use tokio::time::Instant;
use tracing::instrument;
use tracing::warn;

use crate::elicitation_client_service::ElicitationClientService;
use crate::http_client_adapter::InitializeSessionCleanup;
use crate::http_client_adapter::InitializeSessionGuard;
use crate::http_client_adapter::MAX_JSON_RESPONSE_BODY_BYTES;
use crate::http_client_adapter::StreamableHttpClientAdapter;
use crate::http_client_adapter::StreamableHttpClientAdapterError;
use crate::oauth::OAuthPersistor;
use crate::oauth::OAuthRequestAuthority;
use crate::oauth::StoredOAuthTokens;
use crate::oauth::load_oauth_tokens_with_authority;
use crate::oauth_http_client::OAuthHttpClientAdapter;
use crate::stdio_server_launcher::StdioServerCommand;
use crate::stdio_server_launcher::StdioServerLauncher;
use crate::stdio_server_launcher::StdioServerProcessHandle;
use crate::stdio_server_launcher::StdioServerTransport;
use crate::utils::build_default_headers;
use codex_config::types::OAuthCredentialsStoreMode;

#[path = "streamable_http_retry.rs"]
mod streamable_http_retry;


use self::streamable_http_retry::HandshakeError;
use self::streamable_http_retry::STREAMABLE_HTTP_RETRY_DELAYS_MS;

enum PendingTransport {
    Stdio {
        transport: StdioServerTransport,
    },
    StreamableHttp {
        transport: StreamableHttpClientTransport<StreamableHttpClientAdapter>,
        initialize_deadline: Arc<StdMutex<Option<Instant>>>,
        initialize_session: Arc<InitializeSessionCleanup>,
    },
    StreamableHttpWithOAuth {
        transport: StreamableHttpClientTransport<AuthClient<StreamableHttpClientAdapter>>,
        oauth_persistor: OAuthPersistor,
        initialize_deadline: Arc<StdMutex<Option<Instant>>>,
        initialize_session: Arc<InitializeSessionCleanup>,
    },
}

enum ClientState {
    Connecting { transport: PendingTransport },
    Initializing(Arc<AtomicBool>),
    Ready {
        service: Arc<RunningService<RoleClient, ElicitationClientService>>,
        oauth: Option<OAuthPersistor>,
    },
    Closed,
}

// The transport is single-use. A dropped handshake must not leave an active
// initializer marker behind, even when it cannot restore that transport.
struct InitializationAttempt(Arc<AtomicBool>);

impl Drop for InitializationAttempt {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

type SharedOAuthRuntime =
    Arc<Mutex<Option<(AuthClient<StreamableHttpClientAdapter>, OAuthPersistor)>>>;

#[derive(Clone)]
enum TransportRecipe {
    Stdio {
        command: StdioServerCommand,
        launcher: Arc<dyn StdioServerLauncher>,
    },
    StreamableHttp {
        server_name: String,
        codex_home: PathBuf,
        url: String,
        bearer_token: Option<String>,
        http_headers: Option<HashMap<String, String>>,
        env_http_headers: Option<HashMap<String, String>>,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        http_client: Arc<dyn HttpClient>,
        auth_provider: Option<SharedAuthProvider>,
        active_auth_provider: Arc<StdMutex<Option<SharedAuthProvider>>>,
        oauth_runtime: SharedOAuthRuntime,
        oauth_observation: Arc<AtomicU8>,
        oauth_authority: Arc<StdMutex<Option<OAuthRequestAuthority>>>,
    },
}

#[derive(Clone)]
struct InitializeContext {
    timeout: Option<Duration>,
    client_service: ElicitationClientService,
}

#[derive(Clone)]
pub(crate) struct ElicitationPauseState {
    timing: watch::Sender<ElicitationTiming>,
}

// Without a parent request identity, human wait is excluded from the budgets
// of the outstanding cohort, but cannot keep unrelated work alive indefinitely.
const MAX_UNCORRELATED_ELICITATION_PAUSE: Duration = Duration::from_secs(300);

#[derive(Clone, Default)]
pub(crate) struct ElicitationPauseRegistry {
    operations: Arc<StdMutex<Vec<ElicitationPauseState>>>,
}

impl ElicitationPauseRegistry {
    fn register(&self, state: ElicitationPauseState) -> ElicitationOperationRegistration {
        self.operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(state.clone());
        ElicitationOperationRegistration {
            registry: self.clone(),
            state,
        }
    }

    pub(crate) fn enter(&self) -> Vec<ElicitationPauseGuard> {
        let operations = self
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // RMCP supplies no parent-operation identity for elicitation. Its
        // progressToken identifies the incoming request, not our tools/call;
        // comparing the two directions' counters can pause the wrong call.
        // With no parent identity, pause only the operations already outstanding
        // when the dialog arrives. Each receives at most five minutes of this
        // ambiguous pause over its entire lifetime; later work is never paused.
        let bounded = operations.len() > 1;
        let paused = operations.iter().map(|state| state.enter(bounded)).collect();
        drop(operations);
        if bounded {
            warn!(
                max_pause_sec = MAX_UNCORRELATED_ELICITATION_PAUSE.as_secs(),
                "concurrent MCP elicitation has no parent identity; applying a bounded pause to outstanding request budgets"
            );
        }
        paused
    }
}

struct ElicitationOperationRegistration {
    registry: ElicitationPauseRegistry,
    state: ElicitationPauseState,
}


impl Drop for ElicitationOperationRegistration {
    fn drop(&mut self) {
        self.registry
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|state| !state.timing.same_channel(&self.state.timing));
    }
}

#[derive(Clone, Copy)]
struct ElicitationTiming {
    active_count: usize,
    bounded_count: usize,
    bounded_remaining: Duration,
    ambiguous_pause: bool,
    active_elapsed: Duration,
    active_since: Instant,
}

impl ElicitationTiming {
    fn active_time(&self) -> Duration {
        self.active_elapsed
            + if self.active_count == 0 {
                if self.bounded_count == 0 {
                    self.active_since.elapsed()
                } else {
                    self.active_since
                        .elapsed()
                        .saturating_sub(self.bounded_remaining)
                }
            } else {
                Duration::ZERO
            }
    }

    fn settle(&mut self) {
        let elapsed = self.active_since.elapsed();
        self.active_elapsed = self.active_time();
        if self.active_count == 0 && self.bounded_count > 0 {
            self.bounded_remaining = self.bounded_remaining.saturating_sub(elapsed);
        }
        self.active_since = Instant::now();
    }
}

impl ElicitationPauseState {
    fn new() -> Self {
        let (timing, _rx) = watch::channel(ElicitationTiming {
            active_count: 0,
            bounded_count: 0,
            bounded_remaining: MAX_UNCORRELATED_ELICITATION_PAUSE,
            ambiguous_pause: false,
            active_elapsed: Duration::ZERO,
            active_since: Instant::now(),
        });
        Self { timing }
    }

    pub(crate) fn enter(&self, bounded: bool) -> ElicitationPauseGuard {
        let mut bounded = bounded;
        self.timing.send_modify(|timing| {
            timing.settle();
            timing.ambiguous_pause |= bounded;
            bounded = timing.ambiguous_pause;
            if bounded {
                timing.bounded_count += 1;
            } else {
                timing.active_count += 1;
            }
        });
        ElicitationPauseGuard {
            pause_state: self.clone(),
            bounded,
        }
    }

    fn subscribe(&self) -> watch::Receiver<ElicitationTiming> {
        self.timing.subscribe()
    }
}

pub(crate) struct ElicitationPauseGuard {
    pause_state: ElicitationPauseState,
    bounded: bool,
}

impl Drop for ElicitationPauseGuard {
    fn drop(&mut self) {
        self.pause_state.timing.send_modify(|timing| {
            timing.settle();
            if self.bounded {
                timing.bounded_count -= 1;
            } else {
                timing.active_count -= 1;
            }
        });
    }
}

async fn active_time_timeout<T, Fut>(
    duration: Duration,
    mut pause_state: watch::Receiver<ElicitationTiming>,
    operation: Fut,
) -> std::result::Result<T, ()>
where
    Fut: Future<Output = T>,
{
    let started = pause_state.borrow_and_update().active_time();
    tokio::pin!(operation);
    loop {
        let (active_count, active_time, bounded_remaining) = {
            let timing = pause_state.borrow_and_update();
            let bounded_remaining = if timing.bounded_count > 0 {
                timing.bounded_remaining.saturating_sub(timing.active_since.elapsed())
            } else {
                Duration::ZERO
            };
            (timing.active_count, timing.active_time(), bounded_remaining)
        };
        let remaining = duration.saturating_sub(active_time.saturating_sub(started));
        if remaining.is_zero() {
            return Err(());
        }
        tokio::select! {
            result = &mut operation => return Ok(result),
            _ = time::sleep(remaining.saturating_add(bounded_remaining)), if active_count == 0 => {},
            changed = pause_state.changed() => {
                if changed.is_err() {
                    let remaining = duration.saturating_sub(
                        pause_state.borrow().active_time().saturating_sub(started)
                    );
                    return time::timeout(remaining, operation).await.map_err(|_| ());
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ClientOperationError {
    #[error(transparent)]
    Service(#[from] rmcp::service::ServiceError),
    #[error(
        "MCP tools/call response unavailable; completion unknown; execution may have completed; check its state before retrying: {source}"
    )]
    CompletionUnknown {
        #[source]
        source: anyhow::Error,
    },
    #[error("timed out awaiting {label} after {duration:.0?}{}", if *completion_unknown {
        "; execution may have completed; check its state before retrying"
    } else {
        ""
    })]
    Timeout {
        label: String,
        duration: Duration,
        completion_unknown: bool,
    },
    #[error(
        "MCP server did not answer a liveness ping within {probe:.0?} after an earlier request to it timed out; this tools/call was not sent"
    )]
    Unresponsive { probe: Duration },
    #[error("MCP liveness ping failed; this tools/call was not sent")]
    LivenessProbeFailed,
}

/// Upper bound for the liveness ping that gates a call after a timeout.
const LIVENESS_PROBE_MAX: Duration = Duration::from_secs(10);

/// Limit detached recovery even for clients that opted out of a startup timeout.
const DEFAULT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum LivenessProbeOutcome {
    Responsive,
    TimedOut,
    Failed,
}

type LivenessObservation = watch::Receiver<Option<LivenessProbeOutcome>>;

// This state belongs to one physical session, not to its replaceable client.
// Keep old completions and timeout observations from touching a new session.
#[derive(Default)]
pub(crate) struct SessionLiveness {
    epoch: u64,
    suspect: bool,
    probe: Option<LivenessObservation>,
}

impl SessionLiveness {
    fn mark_timeout(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.suspect = true;
        self.probe = None;
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{operation:#}; OAuth credential durability is unconfirmed: {durability}")]
struct OperationAndDurabilityError {
    #[source]
    operation: anyhow::Error,
    durability: anyhow::Error,
}

/// Optional observations owned by the tool-call caller.
#[derive(Clone, Copy, Default)]
pub struct ToolCallObservation<'a> {
    pub wall_timed_out: Option<&'a AtomicBool>,
    /// Set before handing the request to the transport; not a wire receipt.
    pub dispatch_started: Option<&'a AtomicBool>,
    /// Called at the same pre-transport boundary, even if the call is later cancelled.
    pub on_dispatch: Option<&'a (dyn Fn() + Sync)>,
}

/// Only a pending SDK request (not pre-dispatch waits) is evidence of a timeout.
struct WallTimeoutGuard<'a> {
    expired: &'a AtomicBool,
    tracker: OperationRequestTracker,
}

impl Drop for WallTimeoutGuard<'_> {
    fn drop(&mut self) {
        if self.expired.load(Ordering::Relaxed) {
            self.tracker.mark_pending_timeout();
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("timed out handshaking with MCP server after {duration:?}")]
struct InitializeTimeoutError {
    duration: Duration,
}

#[derive(Clone, Copy)]
struct InitializeBudget {
    deadline: Instant,
    timeout: Duration,
}

impl InitializeBudget {
    fn from_timeout(timeout: Duration) -> Result<Self> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow!("MCP initialize timeout is out of range: {timeout:?}"))?;
        Ok(Self { deadline, timeout })
    }

    fn timeout_error(self) -> anyhow::Error {
        InitializeTimeoutError {
            duration: self.timeout,
        }
        .into()
    }

    fn ensure_open(self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(self.timeout_error());
        }
        Ok(())
    }

    async fn observe<T>(budget: Option<Self>, operation: impl Future<Output = T>) -> Result<T> {
        let Some(budget) = budget else {
            return Ok(operation.await);
        };
        budget.ensure_open()?;
        let result = time::timeout_at(budget.deadline, operation)
            .await
            .map_err(|_| budget.timeout_error())?;
        // Tokio can return a ready inner result even when the deadline is due.
        budget.ensure_open()?;
        Ok(result)
    }
}

fn operation_service_error(error: &anyhow::Error) -> Option<&rmcp::service::ServiceError> {
    // The transparent wrapper exposes its inner error's source, not the
    // ServiceError itself, so inspect the wrapper as well as direct errors.
    error.chain().find_map(|source| {
        if let Some(ClientOperationError::Service(error)) =
            source.downcast_ref::<ClientOperationError>()
        {
            Some(error)
        } else {
            source.downcast_ref::<rmcp::service::ServiceError>()
        }
    })
}

/// Whether an operation failed to use its negotiated transport, as opposed to
/// receiving a protocol error or hitting an operation deadline.
pub fn is_transport_failure(error: &anyhow::Error) -> bool {
    matches!(
        operation_service_error(error),
        Some(rmcp::service::ServiceError::TransportClosed | rmcp::service::ServiceError::TransportSend(_))
    )
}

pub fn is_timeout_error(error: &anyhow::Error) -> bool {
    matches!(
        operation_service_error(error),
        Some(rmcp::service::ServiceError::Timeout { .. })
    ) || error.chain().any(|source| {
        source
            .downcast_ref::<ClientOperationError>()
            .is_some_and(|error| matches!(error, ClientOperationError::Timeout { .. }))
            || source.downcast_ref::<InitializeTimeoutError>().is_some()
    })
}

type RunningClientService = RunningService<RoleClient, ElicitationClientService>;

#[derive(Clone)]
struct TrackedRequest {
    service: Arc<RunningClientService>,
    id: RequestId,
}

#[derive(Clone)]
struct OperationRequestTracker {
    current: Arc<StdMutex<Option<TrackedRequest>>>,
    pause_state: ElicitationPauseState,
    pause_registry: Option<ElicitationPauseRegistry>,
}

impl OperationRequestTracker {
    fn new(pause_registry: Option<ElicitationPauseRegistry>) -> Self {
        Self {
            current: Arc::default(),
            pause_state: ElicitationPauseState::new(),
            pause_registry,
        }
    }
    fn register(&self, service: Arc<RunningClientService>, id: RequestId) {
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(TrackedRequest { service, id });
    }

    fn clear(&self, id: &RequestId) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.as_ref().is_some_and(|request| &request.id == id) {
            *current = None;
        }
    }

    fn mark_pending_timeout(&self) -> bool {
        let current = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(request) = current.as_ref() else {
            return false;
        };
        request.service.service().liveness().lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark_timeout();
        true
    }

    async fn cancel_current(&self, reason: &str) {
        let request = self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(TrackedRequest { service, id }) = request else {
            return;
        };
        let notification = ClientNotification::CancelledNotification(CancelledNotification::new(
            CancelledNotificationParam::new(Some(id), Some(reason.to_string())),
        ));
        if let Err(error) = service.send_notification(notification).await {
            warn!("failed to send MCP request cancellation: {error}");
        }
    }
}

struct OperationCancellationGuard {
    tracker: Option<OperationRequestTracker>,
    runtime: Option<tokio::runtime::Handle>,
}

impl OperationCancellationGuard {
    fn new(tracker: OperationRequestTracker) -> Self {
        Self {
            tracker: Some(tracker),
            runtime: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn disarm(&mut self) {
        self.tracker = None;
    }
}

impl Drop for OperationCancellationGuard {
    fn drop(&mut self) {
        let Some(tracker) = self.tracker.take() else {
            return;
        };
        let Some(runtime) = self
            .runtime
            .take()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        else {
            return;
        };
        runtime.spawn(async move {
            tracker.cancel_current("request cancelled").await;
        });
    }
}

fn streamable_http_config(uri: impl Into<Arc<str>>) -> StreamableHttpClientTransportConfig {
    StreamableHttpClientTransportConfig::with_uri(uri)
        .max_json_response_size(MAX_JSON_RESPONSE_BODY_BYTES)
}

async fn send_tracked_request(
    service: Arc<RunningClientService>,
    tracker: OperationRequestTracker,
    request: ClientRequest,
    options: rmcp::service::PeerRequestOptions,
) -> std::result::Result<ServerResult, rmcp::service::ServiceError> {
    send_tracked_request_observed(service, tracker, request, options, None, None).await
}

async fn send_tracked_request_observed(
    service: Arc<RunningClientService>,
    tracker: OperationRequestTracker,
    request: ClientRequest,
    options: rmcp::service::PeerRequestOptions,
    attempted: Option<&AtomicBool>,
    on_dispatch: Option<&(dyn Fn() + Sync)>,
) -> std::result::Result<ServerResult, rmcp::service::ServiceError> {
    let item_token = options
        .meta
        .as_ref()
        .and_then(RequestMetaObject::get_progress_token)
        .filter(|token| matches!(
            &token.0,
            rmcp::model::NumberOrString::String(value)
                if codex_protocol::mcp::decode_tool_call_progress_token(value).is_some()
        ));
    let routes = service.service().progress_routes();
    let registration = match item_token {
        Some(_) => Some(routes.registration.lock().await),
        None => None,
    };
    let _pause_registration = tracker
        .pause_registry
        .as_ref()
        .map(|registry| registry.register(tracker.pause_state.clone()));
    if let Some(attempted) = attempted {
        // From here a transport error or future drop does not prove no send.
        attempted.store(true, Ordering::Release);
    }
    if let Some(on_dispatch) = on_dispatch {
        on_dispatch();
    }
    let handle = service
        .peer()
        .send_request_with_option(request, options)
        .await?;
    let _progress_route = item_token
        .map(|token| routes.register(handle.progress_token.clone(), token));
    drop(registration);
    let id = handle.id.clone();
    tracker.register(service, id.clone());
    let response = handle.await_response().await;
    if tracker.pause_registry.is_some()
        && matches!(&response, Err(rmcp::service::ServiceError::Timeout { .. }))
    {
        tracker.mark_pending_timeout();
    }
    tracker.clear(&id);
    response
}

#[derive(Debug, Clone, PartialEq)]
pub enum Elicitation {
    Mcp(ElicitRequestParams),
    OpenAiForm {
        meta: Option<serde_json::Value>,
        message: String,
        requested_schema: serde_json::Value,
    },
}

impl Elicitation {
    pub fn meta(&self) -> Option<&serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::Mcp(request) => request.meta().map(|meta| &meta.0.0),
            Self::OpenAiForm { meta, .. } => meta.as_ref().and_then(serde_json::Value::as_object),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationResponse {
    pub action: ElicitationAction,
    pub content: Option<serde_json::Value>,
    #[serde(rename = "_meta")]
    pub meta: Option<serde_json::Value>,
}

impl From<ElicitResult> for ElicitationResponse {
    fn from(value: ElicitResult) -> Self {
        Self {
            action: value.action,
            content: value.content,
            meta: value.meta.map(|meta| serde_json::Value::Object(meta.0)),
        }
    }
}

impl From<ElicitationResponse> for ElicitResult {
    /// Preserves object metadata supported by RMCP. Non-object metadata is omitted;
    /// the runtime's custom response serializer supports arbitrary JSON metadata.
    fn from(value: ElicitationResponse) -> Self {
        let mut result = Self::new(value.action);
        result.content = value.content;
        result.meta = value.meta.and_then(|meta| match meta {
            serde_json::Value::Object(meta) => Some(rmcp::model::MetaObject(meta)),
            _ => None,
        });
        result
    }
}

/// Interface for sending elicitation requests to the UI and awaiting a response.
pub type SendElicitation = Box<
    dyn Fn(RequestId, Elicitation) -> BoxFuture<'static, Result<ElicitationResponse>> + Send + Sync,
>;

/// Interface for forwarding MCP progress notifications to the runtime.
pub type SendProgress =
    Box<dyn Fn(ProgressNotificationParam) -> BoxFuture<'static, ()> + Send + Sync>;

/// Interface for forwarding `notifications/tools/list_changed` to the catalog owner.
pub type SendToolListChanged = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Interface for invalidating a server's resource cache on resource notifications.
pub type SendResourceChanged = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

pub struct ToolWithConnectorId {
    pub tool: Tool,
    pub connector_id: Option<String>,
    pub connector_name: Option<String>,
    pub connector_description: Option<String>,
}

pub struct ListToolsWithConnectorIdResult {
    pub next_cursor: Option<String>,
    pub tools: Vec<ToolWithConnectorId>,
}

type RecoveryOutcome = std::result::Result<(), Arc<anyhow::Error>>;
type RecoveryObservation = watch::Receiver<Option<RecoveryOutcome>>;

struct InFlightRecovery {
    failed_service: Weak<RunningClientService>,
    observation: RecoveryObservation,
}

#[derive(Debug)]
struct SharedRecoveryError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedRecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for SharedRecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

impl SharedRecoveryError {
    fn into_anyhow(error: Arc<anyhow::Error>) -> anyhow::Error {
        anyhow::Error::new(Self(error))
    }
}

// Only the detached recovery owner clears the in-flight slot. A short-lived
// observer can leave without cancelling the handshake or waking other waiters.
struct RecoveryOwner {
    slot: Arc<StdMutex<Option<InFlightRecovery>>>,
    sender: watch::Sender<Option<RecoveryOutcome>>,
    observation: RecoveryObservation,
}

impl Drop for RecoveryOwner {
    fn drop(&mut self) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|active| active.observation.same_channel(&self.observation))
        {
            slot.take();
        }
        self.sender.send_if_modified(|outcome| {
            if outcome.is_some() {
                return false;
            }
            *outcome = Some(Err(Arc::new(anyhow!("MCP session recovery was cancelled"))));
            true
        });
    }
}

/// MCP client implemented on top of the official `rmcp` SDK.
/// https://github.com/modelcontextprotocol/rust-sdk
pub struct RmcpClient {
    state: Arc<Mutex<ClientState>>,
    stdio_process: Option<StdioServerProcessHandle>,
    transport_recipe: Arc<TransportRecipe>,
    initialize_context: Arc<Mutex<Option<InitializeContext>>>,
    session_recovery: Arc<StdMutex<Option<InFlightRecovery>>>,
    session_generation: Arc<AtomicU64>,
    elicitation_pause_state: ElicitationPauseRegistry,
}

impl RmcpClient {
    pub async fn new_stdio_client(
        program: OsString,
        args: Vec<OsString>,
        env: Option<HashMap<OsString, OsString>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<String>,
        launcher: Arc<dyn StdioServerLauncher>,
    ) -> io::Result<Self> {
        Self::new_stdio_client_with_startup_deadline(
            program, args, env, env_vars, cwd, launcher, None,
        )
        .await
    }

    /// Use the manager's startup deadline for local executable lookup. The
    /// launch owner retains custody of any process that has already started.
    pub async fn new_stdio_client_with_startup_deadline(
        program: OsString,
        args: Vec<OsString>,
        env: Option<HashMap<OsString, OsString>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<String>,
        launcher: Arc<dyn StdioServerLauncher>,
        startup_deadline: Option<Instant>,
    ) -> io::Result<Self> {
        let transport_recipe = TransportRecipe::Stdio {
            command: StdioServerCommand::new(program, args, env, env_vars.to_vec(), cwd)
                .with_startup_deadline(startup_deadline),
            launcher,
        };
        let transport = Self::create_pending_transport(&transport_recipe)
            .await
            .map_err(io::Error::other)?;
        let stdio_process = match &transport {
            PendingTransport::Stdio { transport } => Some(transport.process_handle()),
            PendingTransport::StreamableHttp { .. }
            | PendingTransport::StreamableHttpWithOAuth { .. } => None,
        };

        Ok(Self {
            state: Arc::new(Mutex::new(ClientState::Connecting { transport })),
            stdio_process,
            transport_recipe: Arc::new(transport_recipe),
            initialize_context: Arc::default(),
            session_recovery: Arc::default(),
            session_generation: Arc::default(),
            elicitation_pause_state: ElicitationPauseRegistry::default(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new_streamable_http_client(
        server_name: &str,
        codex_home: PathBuf,
        url: &str,
        bearer_token: Option<String>,
        http_headers: Option<HashMap<String, String>>,
        env_http_headers: Option<HashMap<String, String>>,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        http_client: Arc<dyn HttpClient>,
        auth_provider: Option<SharedAuthProvider>,
    ) -> Result<Self> {
        let transport_recipe = TransportRecipe::StreamableHttp {
            server_name: server_name.to_string(),
            codex_home,
            url: url.to_string(),
            bearer_token,
            http_headers,
            env_http_headers,
            store_mode,
            keyring_backend_kind,
            http_client,
            auth_provider,
            active_auth_provider: Arc::default(),
            oauth_runtime: Arc::default(),
            oauth_observation: Arc::default(),
            oauth_authority: Arc::default(),
        };
        let transport = Self::create_pending_transport(&transport_recipe).await?;
        Ok(Self {
            state: Arc::new(Mutex::new(ClientState::Connecting { transport })),
            stdio_process: None,
            transport_recipe: Arc::new(transport_recipe),
            initialize_context: Arc::default(),
            session_recovery: Arc::default(),
            session_generation: Arc::default(),
            elicitation_pause_state: ElicitationPauseRegistry::default(),
        })
    }

    // Give internal work custody of session state without exposing a new
    // public client-cloning contract.
    fn background_client(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            stdio_process: self.stdio_process.clone(),
            transport_recipe: Arc::clone(&self.transport_recipe),
            initialize_context: Arc::clone(&self.initialize_context),
            session_recovery: Arc::clone(&self.session_recovery),
            session_generation: Arc::clone(&self.session_generation),
            elicitation_pause_state: self.elicitation_pause_state.clone(),
        }
    }

    /// Perform the initialization handshake with the MCP server.
    /// https://modelcontextprotocol.io/specification/2025-06-18/basic/lifecycle#initialization
    #[instrument(level = "trace", skip_all)]
    pub async fn initialize(
        &self,
        params: InitializeRequestParams,
        timeout: Option<Duration>,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
    ) -> Result<InitializeResult> {
        self.initialize_with_tool_list_changed(
            params,
            timeout,
            send_elicitation,
            send_progress,
            Box::new(|| async {}.boxed()),
        )
        .await
    }

    /// Performs initialization and forwards tool-catalog change notifications.
    #[instrument(level = "trace", skip_all)]
    pub async fn initialize_with_tool_list_changed(
        &self,
        params: InitializeRequestParams,
        timeout: Option<Duration>,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
        send_tool_list_changed: SendToolListChanged,
    ) -> Result<InitializeResult> {
        self.initialize_with_notifications(
            params,
            timeout,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
            Box::new(|| async {}.boxed()),
        )
        .await
    }

    /// Performs initialization and forwards tool and resource change notifications.
    #[instrument(level = "trace", skip_all)]
    pub async fn initialize_with_notifications(
        &self,
        params: InitializeRequestParams,
        timeout: Option<Duration>,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
        send_tool_list_changed: SendToolListChanged,
        send_resource_changed: SendResourceChanged,
    ) -> Result<InitializeResult> {
        self.initialize_with_notifications_with_budget(
            params,
            timeout.map(InitializeBudget::from_timeout).transpose()?,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
            send_resource_changed,
        )
        .await
    }

    /// Initialize within the caller's existing startup deadline, without
    /// restarting the clock after transport construction.
    #[allow(clippy::too_many_arguments)]
    #[instrument(level = "trace", skip_all)]
    pub async fn initialize_with_notifications_until(
        &self,
        params: InitializeRequestParams,
        deadline: Instant,
        timeout: Duration,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
        send_tool_list_changed: SendToolListChanged,
        send_resource_changed: SendResourceChanged,
    ) -> Result<InitializeResult> {
        self.initialize_with_notifications_with_budget(
            params,
            Some(InitializeBudget { deadline, timeout }),
            send_elicitation,
            send_progress,
            send_tool_list_changed,
            send_resource_changed,
        )
        .await
    }

    async fn initialize_with_notifications_with_budget(
        &self,
        params: InitializeRequestParams,
        budget: Option<InitializeBudget>,
        send_elicitation: SendElicitation,
        send_progress: SendProgress,
        send_tool_list_changed: SendToolListChanged,
        send_resource_changed: SendResourceChanged,
    ) -> Result<InitializeResult> {
        let client_service = ElicitationClientService::new(
            params.clone(),
            send_elicitation,
            send_progress,
            send_tool_list_changed,
            send_resource_changed,
            self.elicitation_pause_state.clone(),
        );
        let (pending_transport, _attempt) = {
            let mut guard = InitializeBudget::observe(budget, self.state.lock()).await?;
            match &*guard {
                ClientState::Connecting { .. } => {}
                ClientState::Initializing(active) if active.load(Ordering::Acquire) => {
                    return Err(anyhow!("MCP client is already initializing"));
                }
                ClientState::Initializing(_) => {
                    return Err(anyhow!(
                        "MCP initialization previously failed or was cancelled; the transport was consumed"
                    ));
                }
                ClientState::Ready { .. } => return Err(anyhow!("client already initialized")),
                ClientState::Closed => return Err(anyhow!("MCP client is shut down")),
            }
            let active = Arc::new(AtomicBool::new(true));
            let ClientState::Connecting { transport } = std::mem::replace(
                &mut *guard, ClientState::Initializing(Arc::clone(&active)),
            ) else {
                unreachable!("initialization checked the state under the same lock");
            };
            (transport, InitializationAttempt(active))
        };

        let (service, oauth_persistor) = self
            .connect_pending_transport_with_initialize_retries(
                pending_transport,
                client_service.clone(),
                budget,
            )
            .await?;

        let peer_info = service
            .peer()
            .peer_info()
            .ok_or_else(|| anyhow!("handshake succeeded but server info was missing"))?;
        // The `initialize` handshake always reports the server implementation.
        let server_info = peer_info
            .server_info
            .clone()
            .ok_or_else(|| anyhow!("handshake succeeded but server info was missing"))?;
        let mut initialize_result = InitializeResult::new(peer_info.capabilities.clone())
            .with_protocol_version(peer_info.protocol_version.clone())
            .with_server_info(server_info);
        initialize_result.instructions = peer_info.instructions.clone();
        initialize_result.meta = peer_info.meta.clone();

        {
            let mut initialize_context =
                InitializeBudget::observe(budget, self.initialize_context.lock()).await?;
            // Shutdown takes the same locks in the same order. Do not publish
            // callbacks until we know there will be a Ready owner for them.
            let mut guard = InitializeBudget::observe(budget, self.state.lock()).await?;
            if matches!(*guard, ClientState::Closed) {
                return Err(anyhow!("MCP client is shut down"));
            }
            *initialize_context = Some(InitializeContext {
                timeout: budget.map(|budget| budget.timeout),
                client_service,
            });
            *guard = ClientState::Ready {
                service,
                oauth: oauth_persistor.clone(),
            };
            self.session_generation.fetch_add(1, Ordering::AcqRel);
        }

        // Publishing Ready is the successful handshake boundary. Durability
        // has separate custody and cannot turn this success into a timeout.
        Self::start_initialize_persistence(oauth_persistor);

        Ok(initialize_result)
    }



    async fn request_tools_page_with_timing(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<(ListToolsResult, Duration)> {
        let result = self
            .run_service_operation_with_timing(
                "tools/list",
                timeout,
                None,
                move |service, tracker| {
                    let request = params
                        .clone()
                        .map(ListToolsRequest::with_param)
                        .unwrap_or_default();
                    async move {
                        match send_tracked_request(
                            service,
                            tracker,
                            ClientRequest::ListToolsRequest(request),
                            rmcp::service::PeerRequestOptions::no_options(),
                        )
                        .await?
                        {
                            ServerResult::ListToolsResult(result) => Ok(result),
                            _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                        }
                    }
                    .boxed()
                },
            )
            .await;
        self.observe_oauth_in_background();
        result
    }


    /// Reports active time so a multi-page catalog can share one timeout budget
    /// without charging interactive elicitation waits to that budget.
    pub async fn list_tools_with_connector_ids_with_timing(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<(ListToolsWithConnectorIdResult, Duration)> {
        let (result, active_time) = self.request_tools_page_with_timing(params, timeout).await?;
        let conversion_start = Instant::now();
        let result = Self::tools_with_connector_ids(result);
        Ok((result, active_time + conversion_start.elapsed()))
    }

    fn tools_with_connector_ids(result: ListToolsResult) -> ListToolsWithConnectorIdResult {
        let tools = result
            .tools
            .into_iter()
            .map(|tool| {
                let meta = tool.meta.as_ref();
                let connector_id = Self::meta_string(meta, "connector_id");
                let connector_name = Self::meta_string(meta, "connector_name")
                    .or_else(|| Self::meta_string(meta, "connector_display_name"));
                let connector_description = Self::meta_string(meta, "connector_description")
                    .or_else(|| Self::meta_string(meta, "connectorDescription"));
                ToolWithConnectorId {
                    tool,
                    connector_id,
                    connector_name,
                    connector_description,
                }
            })
            .collect();
        ListToolsWithConnectorIdResult {
            next_cursor: result.next_cursor,
            tools,
        }
    }

    fn meta_string(meta: Option<&rmcp::model::MetaObject>, key: &str) -> Option<String> {
        meta.and_then(|meta| meta.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    pub async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourcesResult> {
        self.list_resources_bound(params, timeout, None).await
    }

    pub async fn list_resources_bound(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
        expected_generation: Option<u64>,
    ) -> Result<ListResourcesResult> {
        let result = self
            .run_service_operation_with_timing("resources/list", timeout, expected_generation, move |service, tracker| {
                let request = params
                    .clone()
                    .map(ListResourcesRequest::with_param)
                    .unwrap_or_default();
                async move {
                    match send_tracked_request(
                        service,
                        tracker,
                        ClientRequest::ListResourcesRequest(request),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await?
                    {
                        ServerResult::ListResourcesResult(result) => Ok(result),
                        _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                    }
                }
                .boxed()
            })
            .await;
        self.observe_oauth_in_background();
        result.map(|(page, _)| page)
    }

    pub async fn list_resource_templates(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourceTemplatesResult> {
        self.list_resource_templates_bound(params, timeout, None).await
    }

    pub async fn list_resource_templates_bound(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
        expected_generation: Option<u64>,
    ) -> Result<ListResourceTemplatesResult> {
        let result = self
            .run_service_operation_with_timing(
                "resources/templates/list",
                timeout,
                expected_generation,
                move |service, tracker| {
                    let request = params
                        .clone()
                        .map(ListResourceTemplatesRequest::with_param)
                        .unwrap_or_default();
                    async move {
                        match send_tracked_request(
                            service,
                            tracker,
                            ClientRequest::ListResourceTemplatesRequest(request),
                            rmcp::service::PeerRequestOptions::no_options(),
                        )
                        .await?
                        {
                            ServerResult::ListResourceTemplatesResult(result) => Ok(result),
                            _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                        }
                    }
                    .boxed()
                },
            )
            .await;
        self.observe_oauth_in_background();
        result.map(|(page, _)| page)
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        timeout: Option<Duration>,
    ) -> Result<ReadResourceResult> {
        let result = self
            .run_service_operation("resources/read", timeout, move |service, tracker| {
                let request = ReadResourceRequest::new(params.clone());
                async move {
                    match send_tracked_request(
                        service,
                        tracker,
                        ClientRequest::ReadResourceRequest(request),
                        rmcp::service::PeerRequestOptions::no_options(),
                    )
                    .await?
                    {
                        ServerResult::ReadResourceResult(result) => Ok(result),
                        _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                    }
                }
                .boxed()
            })
            .await;
        self.observe_oauth_in_background();
        result
    }

    pub async fn call_tool(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<CallToolResult> {
        self.call_tool_with_generation(
            name,
            arguments,
            meta,
            timeout,
            None,
            ToolCallObservation::default(),
        )
        .await
    }

    /// Use the same transport generation that supplied the caller's tool contract.
    pub async fn call_tool_for_generation(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
        generation: u64,
    ) -> Result<CallToolResult> {
        self.call_tool_for_generation_with_wall_timeout(
            name, arguments, meta, timeout, generation, None,
        )
        .await
    }

    /// The wall timeout owner sets the flag before dropping its in-flight call.
    pub async fn call_tool_for_generation_with_wall_timeout(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
        generation: u64,
        wall_timed_out: Option<&AtomicBool>,
    ) -> Result<CallToolResult> {
        self.call_tool_for_generation_observed(
            name,
            arguments,
            meta,
            timeout,
            generation,
            ToolCallObservation {
                wall_timed_out,
                ..Default::default()
            },
        )
        .await
    }

    /// Bind to the negotiated generation and report conservative dispatch admission.
    pub async fn call_tool_for_generation_observed(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
        generation: u64,
        observation: ToolCallObservation<'_>,
    ) -> Result<CallToolResult> {
        self.call_tool_with_generation(
            name,
            arguments,
            meta,
            timeout,
            Some(generation),
            observation,
        )
        .await
    }

    async fn call_tool_with_generation(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
        expected_generation: Option<u64>,
        observation: ToolCallObservation<'_>,
    ) -> Result<CallToolResult> {
        let setup_started = Instant::now();
        let arguments = match arguments {
            Some(Value::Object(map)) => Some(map),
            Some(other) => {
                return Err(anyhow!(
                    "MCP tool arguments must be a JSON object, got {}",
                    json_type(&other),
                ));
            }
            None => None,
        };
        let meta = match meta {
            Some(Value::Object(map)) => Some(RequestMetaObject::from(map)),
            Some(other) => {
                return Err(anyhow!(
                    "MCP tool request _meta must be a JSON object, got {}",
                    json_type(&other),
                ));
            }
            None => None,
        };
        // The public timeout covers noninteractive setup and the shared
        // liveness probe. Only elicitation during the request pauses it.
        let setup = self.confirm_liveness_after_timeout(timeout, expected_generation);
        if let Some(duration) = timeout {
            let remaining = duration.saturating_sub(setup_started.elapsed());
            if remaining.is_zero() {
                return Err(Self::tool_setup_timeout(duration));
            }
            time::timeout(remaining, setup)
                .await
                .map_err(|_| Self::tool_setup_timeout(duration))??;
        } else {
            setup.await?;
        }
        let active_timeout = timeout.map(|duration| duration.saturating_sub(setup_started.elapsed()));
        let mut rmcp_params = CallToolRequestParams::new(name);
        rmcp_params.arguments = arguments;
        let attempted = AtomicBool::new(false);
        let attempted = observation.dispatch_started.unwrap_or(&attempted);
        let result = self
            .run_service_operation_with_timing(
                "tools/call",
                active_timeout,
                expected_generation,
                move |service, tracker| {
                    let rmcp_params = rmcp_params.clone();
                    let meta = meta.clone();
                    async move {
                        let mut options = rmcp::service::PeerRequestOptions::no_options();
                        options.meta = meta;
                        let _wall_guard =
                            observation.wall_timed_out.map(|expired| WallTimeoutGuard {
                                expired,
                                tracker: tracker.clone(),
                            });
                        let result = send_tracked_request_observed(
                            service,
                            tracker,
                            ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                                rmcp_params,
                            )),
                            options,
                            Some(attempted),
                            observation.on_dispatch,
                        )
                        .await;
                        match result? {
                            ServerResult::CallToolResult(result) => Ok(result),
                            _ => Err(rmcp::service::ServiceError::UnexpectedResponse),
                        }
                    }
                    .boxed()
                },
            )
            .await;
        // An already received answer must not be lost to a slow disk/keyring
        // observer (including an outer wall-time deadline). OAuth persistence
        // retains responsibility without waiting in the response path.
        self.observe_oauth_in_background();
        result.map(|(result, _)| result).map_err(|source| {
            let received_response = matches!(
                operation_service_error(&source),
                Some(
                    rmcp::service::ServiceError::McpError(_)
                        | rmcp::service::ServiceError::UnexpectedResponse
                        | rmcp::service::ServiceError::InputRequiredRoundsExceeded { .. }
                )
            );
            if attempted.load(Ordering::Acquire) && !received_response && !is_timeout_error(&source) {
                ClientOperationError::CompletionUnknown { source }.into()
            } else {
                source
            }
        })
    }

    fn tool_setup_timeout(duration: Duration) -> anyhow::Error {
        ClientOperationError::Timeout {
            label: "MCP tools/call setup; no call was sent".to_owned(),
            duration,
            completion_unknown: false,
        }
        .into()
    }

    /// Share a hard-bounded probe among observers of the same suspect session
    /// epoch. Elicitation cannot pause a ping, which never needs user input.
    async fn confirm_liveness_after_timeout(
        &self,
        call_timeout: Option<Duration>,
        expected_generation: Option<u64>,
    ) -> Result<()> {
        let service = self.service_for_generation(expected_generation).await?;
        let liveness = Arc::clone(service.service().liveness());
        let mut observation = {
            let mut state = liveness
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.suspect {
                return Ok(());
            }
            if let Some(observation) = &state.probe {
                observation.clone()
            } else {
                let (sender, observation) = watch::channel(None);
                state.probe = Some(observation.clone());
                let client = self.background_client();
                let epoch = state.epoch;
                let liveness = Arc::clone(&liveness);
                tokio::spawn(async move {
                    let outcome = client.run_liveness_probe(service).await;
                    let mut state = liveness
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state.epoch == epoch {
                        state.probe = None;
                        if matches!(outcome, LivenessProbeOutcome::Responsive) {
                            state.suspect = false;
                        }
                    }
                    sender.send_replace(Some(outcome));
                });
                observation
            }
        };
        let probe = call_timeout.map_or(LIVENESS_PROBE_MAX, |timeout| {
            (timeout / 4).min(LIVENESS_PROBE_MAX)
        });
        let outcome = time::timeout(probe, async {
            loop {
                if let Some(outcome) = *observation.borrow_and_update() {
                    return outcome;
                }
                if observation.changed().await.is_err() {
                    return LivenessProbeOutcome::Failed;
                }
            }
        })
        .await;
        match outcome {
            Ok(LivenessProbeOutcome::Responsive) => Ok(()),
            Ok(LivenessProbeOutcome::Failed) => Err(ClientOperationError::LivenessProbeFailed.into()),
            Ok(LivenessProbeOutcome::TimedOut) | Err(_) => {
                Err(ClientOperationError::Unresponsive { probe }.into())
            }
        }
    }

    async fn run_liveness_probe(&self, service: Arc<RunningClientService>) -> LivenessProbeOutcome {
        let tracker = OperationRequestTracker::new(None);
        let mut cancel = OperationCancellationGuard::new(tracker.clone());
        let ping = |service, tracker| async move {
            send_tracked_request(
                service,
                tracker,
                ClientRequest::PingRequest(PingRequest {
                    method: Default::default(),
                    extensions: Default::default(),
                }),
                rmcp::service::PeerRequestOptions::no_options(),
            )
            .await
        };
        match time::timeout(
            LIVENESS_PROBE_MAX,
            self.run_on_service_with_recovery(service, "ping", tracker, &ping, false),
        )
        .await
        {
            Ok(result) => {
                cancel.disarm();
                match result {
                    Ok(_) => LivenessProbeOutcome::Responsive,
                    Err(error) if is_timeout_error(&error) => LivenessProbeOutcome::TimedOut,
                    Err(error)
                        if matches!(
                            operation_service_error(&error),
                            Some(rmcp::service::ServiceError::McpError(_))
                        ) =>
                    {
                        LivenessProbeOutcome::Responsive
                    }
                    Err(_) => LivenessProbeOutcome::Failed,
                }
            }
            Err(_) => LivenessProbeOutcome::TimedOut,
        }
    }

    pub async fn send_custom_notification(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<()> {
        let result = self
            .run_service_operation(
                "notifications/custom",
                /*timeout*/ None,
                move |service, _tracker| {
                    let params = params.clone();
                    async move {
                        service
                            .send_notification(ClientNotification::CustomNotification(
                                CustomNotification {
                                    method: method.to_string(),
                                    params,
                                    extensions: Extensions::new(),
                                },
                            ))
                            .await
                    }
                    .boxed()
                },
            )
            .await;
        self.finish_oauth_operation(result).await
    }

    pub async fn send_custom_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<ServerResult> {
        let response = self
            .run_service_operation(
                "requests/custom",
                /*timeout*/ None,
                move |service, tracker| {
                    let params = params.clone();
                    async move {
                        send_tracked_request(
                            service,
                            tracker,
                            ClientRequest::CustomRequest(CustomRequest::new(method, params)),
                            rmcp::service::PeerRequestOptions::no_options(),
                        )
                        .await
                    }
                    .boxed()
                },
            )
            .await;
        self.finish_oauth_operation(response).await
    }

    async fn service(&self) -> Result<Arc<RunningClientService>> {
        self.service_for_generation(None).await
    }

    async fn service_for_generation(
        &self,
        expected_generation: Option<u64>,
    ) -> Result<Arc<RunningClientService>> {
        let guard = self.state.lock().await;
        if expected_generation.is_some_and(|expected| expected != self.session_generation()) {
            anyhow::bail!("MCP tool catalog changed before dispatch; no call was sent");
        }
        match &*guard {
            ClientState::Ready { service, .. } => Ok(Arc::clone(service)),
            ClientState::Connecting { .. } | ClientState::Initializing(_) => {
                Err(anyhow!("MCP client not initialized"))
            }
            ClientState::Closed => Err(anyhow!("MCP client is shut down")),
        }
    }

    /// Live service health is independent of the original initialization result.
    pub async fn is_healthy(&self) -> bool {
        self.service()
            .await
            .is_ok_and(|service| !service.is_closed() && !service.is_transport_closed())
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation.load(Ordering::Acquire)
    }

    pub fn session_recovery_in_progress(&self) -> bool {
        self.session_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Read peer metadata and its generation under the same replacement lock.
    pub async fn negotiated_session(&self) -> Result<(u64, InitializeResult)> {
        let guard = self.state.lock().await;
        let ClientState::Ready { service, .. } = &*guard else {
            return Err(anyhow!("MCP client is not ready"));
        };
        let peer = service
            .peer()
            .peer_info()
            .ok_or_else(|| anyhow!("MCP peer info is missing"))?;
        let mut result = InitializeResult::new(peer.capabilities.clone())
            .with_protocol_version(peer.protocol_version.clone())
            .with_server_info(
                peer.server_info
                    .clone()
                    .ok_or_else(|| anyhow!("MCP server info is missing"))?,
            );
        result.instructions = peer.instructions.clone();
        result.meta = peer.meta.clone();
        Ok((self.session_generation(), result))
    }

    /// A healthy session may only be adopted while its loaded OAuth authority
    /// still matches the credential store's committed login/logout revision.
    pub async fn has_current_auth_authority(&self) -> bool {
        if !self.managed_auth_scope_is_current() {
            return false;
        }
        let authority = match self.transport_recipe.as_ref() {
            TransportRecipe::StreamableHttp { oauth_authority, .. } => oauth_authority
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            TransportRecipe::Stdio { .. } => None,
        };
        match authority {
            Some(authority) => authority.check().await.is_ok(),
            None => true,
        }
    }

    /// Match transport auth precedence without reading/minting any credentials.
    pub fn managed_auth_scope_is_current(&self) -> bool {
        match self.transport_recipe.as_ref() {
            TransportRecipe::StreamableHttp {
                active_auth_provider, ..
            } => {
                let auth = active_auth_provider.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                auth.as_ref().is_none_or(|auth| auth.validate_auth_scope().is_ok())
            }
            _ => true,
        }
    }

    async fn oauth_persistor(&self) -> Option<OAuthPersistor> {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Ready {
                oauth: Some(runtime),
                ..
            } => Some(runtime.clone()),
            _ => None,
        }
    }

    /// Ask the MCP transport to close gracefully and release a reaped stdio root.
    pub async fn shutdown(&self) -> Result<()> {
        let (previous_state, initialize_context) = {
            let mut context = self.initialize_context.lock().await;
            let mut guard = self.state.lock().await;
            (std::mem::replace(&mut *guard, ClientState::Closed), context.take())
        };
        // Release notification senders owned by the initialize recipe too.
        drop(initialize_context);

        if let ClientState::Ready { service, .. } = previous_state {
            match Arc::try_unwrap(service) {
                Ok(service) => {
                    service.cancel().await.map_err(|error| {
                        anyhow!("failed to close MCP transport gracefully: {error}")
                    })?;
                }
                Err(service) => {
                    service.cancellation_token().cancel();
                    while !service.is_transport_closed() {
                        time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        }

        confirm_and_reap_stdio_process(self.stdio_process.as_ref())
    }

    /// Force-close the process tree after the manager-wide grace period expires.
    pub async fn force_shutdown(&self) {
        if let Some(process) = &self.stdio_process
            && let Err(error) = process.terminate().await
        {
            warn!("failed to terminate MCP stdio server process: {error}");
        }
    }

    /// Persists tokens that RMCP's `AuthClient` refreshed during an operation.
    ///
    /// Refresh itself belongs to `AuthClient`: every request re-checks expiry
    /// under the shared authorization-manager lock, so concurrent operations
    /// near expiry share one token-endpoint call inside their timeouts.
    async fn finish_oauth_operation<T>(&self, result: Result<T>) -> Result<T> {
        if let Some(runtime) = self.oauth_persistor().await
            && let Err(durability) = runtime.observe_after_operation().await
        {
            return match result {
                Ok(value) => {
                    warn!(error = ?durability, "MCP operation completed; OAuth credential durability is unconfirmed");
                    Ok(value)
                }
                Err(operation) => Err(OperationAndDurabilityError { operation, durability }.into()),
            };
        }
        result
    }

    fn observe_oauth_in_background(&self) {
        let TransportRecipe::StreamableHttp {
            oauth_runtime,
            oauth_observation,
            ..
        } = self.transport_recipe.as_ref()
        else {
            return;
        };
        if oauth_runtime.try_lock().is_ok_and(|runtime| runtime.is_none()) {
            return;
        }
        // One owner observes the newest credentials after a burst of
        // operations. Mark dirty even when the owner is about to go idle.
        const RUNNING: u8 = 1;
        const DIRTY: u8 = 2;
        if oauth_observation.fetch_or(RUNNING | DIRTY, Ordering::AcqRel) & RUNNING != 0 {
            return;
        }
        let observation = Arc::clone(oauth_observation);
        let oauth_runtime = Arc::clone(oauth_runtime);
        tokio::spawn(async move {
            loop {
                observation.fetch_and(!DIRTY, Ordering::AcqRel);
                // Reconnects share this runtime, which outlives Ready state.
                let runtime = oauth_runtime.lock().await.as_ref().map(|(_, owner)| owner.clone());
                Self::observe_operation_oauth(runtime).await;
                if observation.compare_exchange(RUNNING, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    break;
                }
            }
        });
    }

    async fn observe_operation_oauth(runtime: Option<OAuthPersistor>) {
        if let Some(runtime) = runtime
            && let Err(error) = runtime.observe_after_operation().await
        {
            warn!(?error, "OAuth credential durability after MCP operation is unconfirmed");
        }
    }

    fn start_initialize_persistence(runtime: Option<OAuthPersistor>) {
        if let Some(runtime) = runtime {
            tokio::spawn(async move {
                if let Err(error) = runtime.persist_if_needed().await {
                    warn!(?error, "MCP session is ready; OAuth credential durability is unconfirmed");
                }
            });
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Single-flight OAuth runtime creation: reinitialization reuses one live credential store"
    )]
    async fn create_pending_transport(
        transport_recipe: &TransportRecipe,
    ) -> Result<PendingTransport> {
        match transport_recipe {
            TransportRecipe::Stdio { command, launcher } => {
                let transport = launcher.launch(command.clone()).await?;
                Ok(PendingTransport::Stdio { transport })
            }
            TransportRecipe::StreamableHttp {
                server_name,
                codex_home,
                url,
                bearer_token,
                http_headers,
                env_http_headers,
                store_mode,
                keyring_backend_kind,
                http_client,
                auth_provider,
                active_auth_provider,
                oauth_runtime,
                oauth_authority,
                ..
            } => {
                // Each transport/worker keeps its own deadline, even when a
                // cancelled handshake outlives its caller or a retry starts.
                let initialize_deadline = Arc::default();
                let default_headers =
                    build_default_headers(http_headers.clone(), env_http_headers.clone())?;
                let auth_provider =
                    if bearer_token.is_some() || default_headers.contains_key(AUTHORIZATION) {
                        None
                    } else {
                        auth_provider.clone()
                    };

                // Reinitialization must reuse the live credential store and
                // refresh lock; disk can lag a one-use refresh-token rotation.
                *active_auth_provider.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = auth_provider.clone();
                let mut cached_oauth = oauth_runtime.lock().await;
                if bearer_token.is_none()
                    && auth_provider.is_none()
                    && !default_headers.contains_key(AUTHORIZATION)
                    && let Some((auth_client, oauth_persistor)) = cached_oauth.as_ref()
                {
                    let mut auth_client = auth_client.clone();
                    auth_client.http_client = auth_client
                        .http_client
                        .with_initialize_deadline(Arc::clone(&initialize_deadline))
                        .with_fresh_initialize_session();
                    let initialize_session = auth_client.http_client.initialize_session();
                    return Ok(PendingTransport::StreamableHttpWithOAuth {
                        transport: StreamableHttpClientTransport::with_client(
                            auth_client,
                            streamable_http_config(url.clone()),
                        ),
                        oauth_persistor: oauth_persistor.clone(),
                        initialize_deadline,
                        initialize_session,
                    });
                }
                let initial_oauth_tokens = if bearer_token.is_none()
                    && auth_provider.is_none()
                    && !default_headers.contains_key(AUTHORIZATION)
                {
                    let codex_home = codex_home.clone();
                    let name = server_name.clone();
                    let url = url.clone();
                    let store_mode = *store_mode;
                    let keyring_backend_kind = *keyring_backend_kind;
                    let (tokens, authority) = tokio::task::spawn_blocking(move || {
                        load_oauth_tokens_with_authority(
                            &codex_home,
                            &name,
                            &url,
                            store_mode,
                            keyring_backend_kind,
                        )
                    })
                    .await??;
                    *oauth_authority.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(authority);
                    tokens
                } else {
                    None
                };
                let request_authority = oauth_authority
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();

                if let Some(initial_tokens) = initial_oauth_tokens.clone() {
                    match create_oauth_transport_and_runtime(OAuthTransportRuntimeParams {
                        server_name,
                        url,
                        codex_home: codex_home.clone(),
                        initial_tokens: initial_tokens.clone(),
                        authority: request_authority.clone().ok_or_else(|| anyhow!("MCP OAuth authority was not loaded"))?,
                        credentials_store: *store_mode,
                        keyring_backend_kind: *keyring_backend_kind,
                        default_headers: default_headers.clone(),
                        http_client: Arc::clone(http_client),
                        initialize_deadline: Arc::clone(&initialize_deadline),
                    })
                    .await
                    {
                        Ok((transport, oauth_persistor, auth_client)) => {
                            let initialize_session = auth_client.http_client.initialize_session();
                            *cached_oauth = Some((auth_client, oauth_persistor.clone()));
                            Ok(PendingTransport::StreamableHttpWithOAuth {
                                transport,
                                oauth_persistor,
                                initialize_deadline,
                                initialize_session,
                            })
                        }
                        Err(err)
                            if err.downcast_ref::<AuthError>().is_some_and(|auth_err| {
                                matches!(auth_err, AuthError::NoAuthorizationSupport)
                            }) =>
                        {
                            let access_token = initial_tokens
                                .token_response
                                .0
                                .access_token()
                                .secret()
                                .to_string();
                            warn!(
                                "OAuth metadata discovery is unavailable for MCP server `{server_name}`; falling back to stored bearer token authentication"
                            );
                            let http_config =
                                streamable_http_config(url.clone())
                                    .auth_header(access_token);
                            let adapter = StreamableHttpClientAdapter::new(
                                Arc::clone(http_client),
                                default_headers,
                                /*auth_provider*/ None,
                                Arc::clone(&initialize_deadline),
                            ).with_oauth_authority(request_authority);
                            let initialize_session = adapter.initialize_session();
                            let transport =
                                StreamableHttpClientTransport::with_client(adapter, http_config);
                            Ok(PendingTransport::StreamableHttp {
                                transport,
                                initialize_deadline,
                                initialize_session,
                            })
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    let mut http_config =
                        streamable_http_config(url.clone());
                    if let Some(bearer_token) = bearer_token.clone() {
                        http_config = http_config.auth_header(bearer_token);
                    }

                    let adapter = StreamableHttpClientAdapter::new(
                        Arc::clone(http_client),
                        default_headers,
                        auth_provider,
                        Arc::clone(&initialize_deadline),
                    ).with_oauth_authority(request_authority);
                    let initialize_session = adapter.initialize_session();
                    let transport =
                        StreamableHttpClientTransport::with_client(adapter, http_config);
                    Ok(PendingTransport::StreamableHttp {
                        transport,
                        initialize_deadline,
                        initialize_session,
                    })
                }
            }
        }
    }

    async fn connect_pending_transport(
        pending_transport: PendingTransport,
        client_service: ElicitationClientService,
        budget: Option<InitializeBudget>,
    ) -> Result<(
        Arc<RunningService<RoleClient, ElicitationClientService>>,
        Option<OAuthPersistor>,
    )> {
        if let Some(budget) = budget {
            budget.ensure_open()?;
        }
        let client_service = client_service.with_fresh_progress_routes();
        let (transport, oauth_persistor, initialize_deadline, initialize_session) =
            match pending_transport {
                PendingTransport::Stdio { transport } => (
                    service::serve_client(client_service, transport).boxed(),
                    None,
                    None,
                    None,
                ),
                PendingTransport::StreamableHttp {
                    transport,
                    initialize_deadline,
                    initialize_session,
                } => (
                    service::serve_client(client_service, transport).boxed(),
                    None,
                    Some(initialize_deadline),
                    Some(initialize_session),
                ),
                PendingTransport::StreamableHttpWithOAuth {
                    transport,
                    oauth_persistor,
                    initialize_deadline,
                    initialize_session,
                } => (
                    service::serve_client(client_service, transport).boxed(),
                    Some(oauth_persistor),
                    Some(initialize_deadline),
                    Some(initialize_session),
                ),
            };
        // RMCP deletes a session only after a completed handshake. Failure,
        // timeout or caller cancellation drops this guard first, which deletes
        // the session the attempt's `initialize` POST was issued.
        let mut initialize_session_guard = initialize_session.map(InitializeSessionGuard::new);
        if let Some(initialize_deadline) = &initialize_deadline {
            *initialize_deadline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                budget.map(|budget| budget.deadline);
        }

        let service_result: Result<_> = async {
            let service = InitializeBudget::observe(budget, transport)
                .await?
                .map_err(|source| anyhow::Error::from(HandshakeError { source }))?;
            if let Some(guard) = &mut initialize_session_guard {
                guard.complete();
            }

            // rmcp 3 caches responses and serves stale ones on errors by default;
            // keep every request fresh, as with rmcp 1.x.
            InitializeBudget::observe(
                budget,
                service
                    .peer()
                    .set_response_cache_config(ClientCacheConfig::disabled()),
            )
            .await?;
            Ok(service)
        }
        .await;
        let service = match service_result {
            Ok(service) => service,
            Err(error) => {
                if let Some(runtime) = oauth_persistor {
                    let persistence = tokio::spawn(async move {
                        if let Err(persist_error) = runtime.persist_if_needed().await {
                            warn!(
                                "failed to persist OAuth tokens after failed initialize: {persist_error}"
                            );
                        }
                    });
                    // Let a retry observe refreshed credentials, but keep storage I/O
                    // within the caller's remaining startup budget. Dropping the join
                    // handle leaves the owned write running to completion.
                    let _ = InitializeBudget::observe(budget, persistence).await;
                }
                // Keep the handshake error even when the separate persistence
                // observer uses up the rest of the initialization budget.
                return Err(error);
            }
        };

        // Clear only after the handshake and cache setup succeed. On failure or
        // caller cancellation, a delayed OAuth retry/bootstrap POST must retain
        // this attempt's deadline, never None or a later transport's budget.
        if let Some(initialize_deadline) = initialize_deadline {
            *initialize_deadline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }

        Ok((Arc::new(service), oauth_persistor))
    }

    async fn run_service_operation<T, F, Fut>(
        &self,
        label: &str,
        timeout: Option<Duration>,
        operation: F,
    ) -> Result<T>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        self.run_service_operation_with_timing(label, timeout, None, operation)
            .await
            .map(|(result, _)| result)
    }

    async fn run_service_operation_with_timing<T, F, Fut>(
        &self,
        label: &str,
        timeout: Option<Duration>,
        expected_generation: Option<u64>,
        operation: F,
    ) -> Result<(T, Duration)>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let tracker = OperationRequestTracker::new(Some(self.elicitation_pause_state.clone()));
        let started = tracker.pause_state.timing.borrow().active_time();
        let mut cancellation_guard = OperationCancellationGuard::new(tracker.clone());
        let operation_future = self.run_service_operation_with_recovery(
            label,
            tracker.clone(),
            expected_generation,
            &operation,
        );
        let result = match timeout {
            Some(duration) => match active_time_timeout(
                duration,
                tracker.pause_state.subscribe(),
                operation_future,
            )
            .await
            {
                Ok(result) => result,
                Err(()) => {
                    let request_was_pending = tracker.mark_pending_timeout();
                    let tracker = tracker.clone();
                    tokio::spawn(async move {
                        tracker.cancel_current("request timeout").await;
                    });
                    Err(ClientOperationError::Timeout {
                        label: label.to_string(),
                        duration,
                        completion_unknown: label == "tools/call" && request_was_pending,
                    }
                    .into())
                }
            },
            None => operation_future.await,
        };
        cancellation_guard.disarm();
        let active_time = tracker
            .pause_state
            .timing
            .borrow()
            .active_time()
            .saturating_sub(started);
        result.map(|result| (result, active_time))
    }

    async fn run_service_operation_with_recovery<T, F, Fut>(
        &self,
        label: &str,
        tracker: OperationRequestTracker,
        expected_generation: Option<u64>,
        operation: &F,
    ) -> Result<T>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let service = self.service_for_generation(expected_generation).await?;
        let result = self.run_on_service_with_recovery(
            service, label, tracker, operation, expected_generation.is_some(),
        ).await?;
        if expected_generation.is_some_and(|generation| generation != self.session_generation()) {
            anyhow::bail!("MCP session changed during the request; restart collection from its first page");
        }
        Ok(result)
    }

    async fn run_on_service_with_recovery<T, F, Fut>(
        &self,
        service: Arc<RunningClientService>,
        label: &str,
        tracker: OperationRequestTracker,
        operation: &F,
        generation_bound: bool,
    ) -> Result<T>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        match Self::run_service_operation_with_transient_retries(
            Arc::clone(&service),
            label,
            tracker.clone(),
            operation,
        )
        .await
        {
            Ok(result) => Ok(result),
            Err(error) if Self::is_session_expired_404(&error) => {
                self.reinitialize_after_session_expiry(&service).await?;
                if label == "tools/call" {
                    anyhow::bail!("MCP session was replaced; refresh tool contracts and obtain fresh authorization before calling the tool again");
                }
                if generation_bound {
                    anyhow::bail!("MCP session expired during collection; restart from the first page");
                }
                let recovered_service = self.service().await?;
                Self::run_service_operation_with_transient_retries(
                    recovered_service,
                    label,
                    tracker,
                    operation,
                )
                .await
                .map_err(Into::into)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn run_service_operation_with_transient_retries<T, F, Fut>(
        service: Arc<RunningClientService>,
        label: &str,
        tracker: OperationRequestTracker,
        operation: &F,
    ) -> std::result::Result<T, ClientOperationError>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        for (attempt, retry_delay_ms) in STREAMABLE_HTTP_RETRY_DELAYS_MS
            .iter()
            .copied()
            .map(Some)
            .chain(std::iter::once(None))
            .enumerate()
        {
            match operation(Arc::clone(&service), tracker.clone())
                .await
                .map_err(ClientOperationError::from)
            {
                Ok(result) => return Ok(result),
                Err(error) if Self::is_retryable_read_operation_error(label, &error) => {
                    let Some(retry_delay_ms) = retry_delay_ms else {
                        return Err(error);
                    };
                    let delay = streamable_http_retry::retry_delay(&error, retry_delay_ms);
                    warn!(
                        attempt = attempt + 1,
                        max_attempts = STREAMABLE_HTTP_RETRY_DELAYS_MS.len() + 1,
                        operation = label,
                        delay_ms = delay.as_millis(),
                        error = %error,
                        "streamable HTTP MCP read operation failed with a retryable error; retrying"
                    );
                    // The enclosing active-time timeout owns the total budget.
                    streamable_http_retry::sleep_with_retry_deadline(delay, None).await;
                }
                Err(error) => return Err(error),
            }
        }

        unreachable!("service operation retry loop should return on success or final error")
    }

    fn is_retryable_read_operation_error(label: &str, error: &ClientOperationError) -> bool {
        if !matches!(
            label,
            "tools/list" | "resources/list" | "resources/templates/list" | "resources/read"
        ) {
            return false;
        }
        let ClientOperationError::Service(rmcp::service::ServiceError::TransportSend(error)) =
            error
        else {
            return false;
        };

        error
            .error
            .downcast_ref::<StreamableHttpError<StreamableHttpClientAdapterError>>()
            .is_some_and(Self::is_retryable_streamable_http_error)
    }

    fn is_session_expired_404(error: &ClientOperationError) -> bool {
        let ClientOperationError::Service(rmcp::service::ServiceError::TransportSend(error)) =
            error
        else {
            return false;
        };

        error
            .error
            .downcast_ref::<StreamableHttpError<StreamableHttpClientAdapterError>>()
            .is_some_and(|error| {
                matches!(
                    error,
                    StreamableHttpError::Client(
                        StreamableHttpClientAdapterError::SessionExpired404
                    )
                )
            })
    }

    async fn reinitialize_after_session_expiry(
        &self,
        failed_service: &Arc<RunningService<RoleClient, ElicitationClientService>>,
    ) -> Result<()> {
        let mut observation = {
            // Check the current service and admit its replacement under one
            // state snapshot, so a failure on the new session cannot join the
            // already-published previous generation's outcome.
            let state = self.state.lock().await;
            let ClientState::Ready { service, .. } = &*state else {
                return Err(anyhow!("MCP client is no longer ready"));
            };
            if !Arc::ptr_eq(service, failed_service) {
                return Ok(());
            }
            let failed = Arc::downgrade(failed_service);
            let mut slot = self
                .session_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(active) = slot.as_ref().filter(|active| active.failed_service.ptr_eq(&failed)) {
                active.observation.clone()
            } else {
                let (sender, observation) = watch::channel(None);
                *slot = Some(InFlightRecovery {
                    failed_service: failed,
                    observation: observation.clone(),
                });
                let owner = RecoveryOwner {
                    slot: Arc::clone(&self.session_recovery),
                    sender,
                    observation: observation.clone(),
                };
                let client = self.background_client();
                let failed_service = Arc::clone(failed_service);
                tokio::spawn(async move {
                    let outcome = client.reinitialize_session(&failed_service).await.map_err(Arc::new);
                    owner.sender.send_replace(Some(outcome));
                    drop(owner);
                });
                observation
            }
        };
        loop {
            if let Some(outcome) = observation.borrow_and_update().clone() {
                return outcome.map_err(SharedRecoveryError::into_anyhow);
            }
            observation
                .changed()
                .await
                .map_err(|_| anyhow!("MCP recovery owner disappeared"))?;
        }
    }

    async fn reinitialize_session(
        &self,
        failed_service: &Arc<RunningService<RoleClient, ElicitationClientService>>,
    ) -> Result<()> {
        {
            let guard = self.state.lock().await;
            match &*guard {
                ClientState::Ready { service, .. } if !Arc::ptr_eq(service, failed_service) => {
                    return Ok(());
                }
                ClientState::Ready { .. } => {}
                ClientState::Connecting { .. } | ClientState::Initializing(_) => {
                    return Err(anyhow!("MCP client not initialized"));
                }
                ClientState::Closed => {
                    return Err(anyhow!("MCP client is shut down"));
                }
            }
        }

        let initialize_context = self
            .initialize_context
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("MCP client cannot recover before initialize succeeds"))?;
        let timeout = initialize_context.timeout.unwrap_or(DEFAULT_RECOVERY_TIMEOUT);
        let budget = Some(InitializeBudget::from_timeout(timeout)?);
        let pending_transport = InitializeBudget::observe(
            budget,
            Self::create_pending_transport(&self.transport_recipe),
        )
        .await??;
        let client_service = initialize_context.client_service.clone();
        let (service, oauth_persistor) = self
            .connect_pending_transport_with_initialize_retries(
                pending_transport,
                initialize_context.client_service,
                budget,
            )
            .await?;

        {
            let mut guard = InitializeBudget::observe(budget, self.state.lock()).await?;
            if matches!(*guard, ClientState::Closed) {
                return Err(anyhow!("MCP client is shut down"));
            }
            *guard = ClientState::Ready {
                service,
                oauth: oauth_persistor.clone(),
            };
            self.session_generation.fetch_add(1, Ordering::AcqRel);
        }

        // The new generation is authoritative now. Notify the catalog owner
        // without making session usability depend on callback completion.
        tokio::spawn(async move {
            if time::timeout(timeout, client_service.notify_session_changed()).await.is_err() {
                warn!("MCP session was replaced, but its catalog-change callback timed out");
            }
        });
        Self::start_initialize_persistence(oauth_persistor);

        Ok(())
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn confirm_and_reap_stdio_process(process: Option<&StdioServerProcessHandle>) -> Result<()> {
    if let Some(process) = process {
        if !process.termination_confirmed() {
            return Err(anyhow!(
                "MCP stdio process termination was not confirmed during graceful shutdown"
            ));
        }
        process.reaped();
    }
    Ok(())
}

struct OAuthTransportRuntimeParams<'a> {
    server_name: &'a str,
    url: &'a str,
    codex_home: PathBuf,
    initial_tokens: StoredOAuthTokens,
    authority: OAuthRequestAuthority,
    credentials_store: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    default_headers: HeaderMap,
    http_client: Arc<dyn HttpClient>,
    initialize_deadline: Arc<StdMutex<Option<Instant>>>,
}

async fn create_oauth_transport_and_runtime(
    params: OAuthTransportRuntimeParams<'_>,
) -> Result<(
    StreamableHttpClientTransport<AuthClient<StreamableHttpClientAdapter>>,
    OAuthPersistor,
    AuthClient<StreamableHttpClientAdapter>,
)> {
    let OAuthTransportRuntimeParams {
        server_name,
        url,
        codex_home,
        initial_tokens,
        authority,
        credentials_store,
        keyring_backend_kind,
        default_headers,
        http_client,
        initialize_deadline,
    } = params;
    let binding = initial_tokens.authorization_server.as_ref()
        .ok_or(AuthError::AuthorizationRequired)?;
    let oauth_http_client = Arc::new(
        OAuthHttpClientAdapter::new(http_client.clone(), url, default_headers.clone())
            .map_err(anyhow::Error::from_boxed)?
            .with_authority(authority.clone())
            .with_resource_override(initial_tokens.oauth_resource.as_deref()),
    );
    let mut manager =
        AuthorizationManager::new_with_oauth_http_client(url, oauth_http_client).await?;
    // Keep accepting metadata without an issuer, but bind it to the
    // discovered endpoints rather than silently rebinding cached credentials.
    manager.set_allow_missing_issuer(true);
    let resolution = manager.resolve_metadata().await?;
    if !resolution.source.is_discovered() || !binding.matches(&resolution.metadata) {
        return Err(AuthError::AuthorizationRequired.into());
    }
    manager.set_metadata(resolution.metadata);

    let credential_store = InMemoryCredentialStore::new();
    let stored = initial_tokens.sdk_credentials();
    credential_store.save(stored.clone()).await?;
    // Match the exact SDK snapshot so initialization does not extend expiry or
    // schedule a rewrite just because the fallback format reconstructed it.
    let mut initial_tokens = initial_tokens;
    initial_tokens.token_received_at = stored.token_received_at;
    initial_tokens.token_response.0 = stored.token_response
        .expect("SDK snapshot of stored OAuth tokens always has a token response");
    let runtime = OAuthPersistor::new(
        server_name.to_string(),
        url.to_string(),
        codex_home,
        credential_store,
        credentials_store,
        keyring_backend_kind,
        Some(initial_tokens),
        authority.clone(),
    );
    manager.set_credential_store(runtime.clone());
    if !manager.initialize_from_store().await? {
        return Err(AuthError::AuthorizationRequired.into());
    }

    let auth_client = AuthClient::new(
        StreamableHttpClientAdapter::new(
            http_client,
            default_headers,
            /*auth_provider*/ None,
            initialize_deadline,
        ).with_oauth_authority(Some(authority.clone())),
        manager,
    );

    let transport = StreamableHttpClientTransport::with_client(
        auth_client.clone(),
        streamable_http_config(url.to_string()),
    );

    Ok((transport, runtime, auth_client))
}

