use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_config::types::McpServerEnvVar;
use codex_exec_server::Environment;
use codex_exec_server::ExecServerError;
use codex_utils_path_uri::LegacyAppPathString;
use futures::FutureExt;
use futures::future::BoxFuture;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResponse;
use rmcp::model::CallToolResult;
use rmcp::model::CancelledNotification;
use rmcp::model::CancelledNotificationParam;
use rmcp::model::ClientNotification;
use rmcp::model::ClientRequest;
use rmcp::model::CustomNotification;
use rmcp::model::CustomRequest;
use rmcp::model::DEFAULT_MRTR_MAX_ROUNDS;
use rmcp::model::ElicitRequestParams;
use rmcp::model::ElicitResult;
use rmcp::model::ElicitationAction;
use rmcp::model::Extensions;
use rmcp::model::InitializeRequestParams;
use rmcp::model::InitializeResult;
use rmcp::model::InputRequiredResult;
use rmcp::model::InputResponses;
use rmcp::model::ListResourceTemplatesRequest;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesRequest;
use rmcp::model::ListResourcesResult;
use rmcp::model::ListToolsRequest;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::PingRequest;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::ProtocolVersion;
use rmcp::model::ReadResourceRequest;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestId;
use rmcp::model::RequestMetaObject;
use rmcp::model::RequestParamsMeta;
use rmcp::model::ServerResult;
use rmcp::service::ClientCacheConfig;
use rmcp::service::RoleClient;
use rmcp::service::RunningService;
use rmcp::service;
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
use crate::executor_process_transport::ExecutorProcessTransport;
use crate::executor_process_transport::StdioServerProcessHandle;
use crate::stdio_server_launcher::ExecutorStdioServerLauncher;
enum ClientState {
    Connecting { transport: Box<ExecutorProcessTransport> },
    Initializing(Arc<AtomicBool>),
    Ready { service: Arc<RunningClientService> },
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

/// Upper bound for handing one request cancellation to the transport: control
/// capacity, queue admission and the local frame write. A draining stdio
/// transport takes this small control frame at once, so the ceiling matches the
/// liveness ping. Expiry is neither an acknowledgement nor proof of no delivery.
const CANCELLATION_DELIVERY_MAX: Duration = LIVENESS_PROBE_MAX;

/// Cancellation deliveries still waiting on any MCP transport in this process.
static PENDING_CANCELLATION_DELIVERIES: AtomicUsize = AtomicUsize::new(0);

struct PendingCancellationDelivery;

impl PendingCancellationDelivery {
    fn begin() -> (Self, usize) {
        let outstanding = PENDING_CANCELLATION_DELIVERIES.fetch_add(1, Ordering::Relaxed) + 1;
        (Self, outstanding)
    }
}

impl Drop for PendingCancellationDelivery {
    fn drop(&mut self) {
        PENDING_CANCELLATION_DELIVERIES.fetch_sub(1, Ordering::Relaxed);
    }
}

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
#[error("handshaking with MCP server failed: {source}")]
struct HandshakeError {
    #[source]
    source: rmcp::service::ClientInitializeError,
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
            || source.downcast_ref::<io::Error>().is_some_and(|error| {
                error.kind() == io::ErrorKind::TimedOut
            })
            || matches!(
                source.downcast_ref::<ExecServerError>(),
                Some(ExecServerError::ProcessStartTimedOut)
            )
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
    dispatch_started: Arc<AtomicBool>,
    pause_state: ElicitationPauseState,
    pause_registry: Option<ElicitationPauseRegistry>,
}

impl OperationRequestTracker {
    fn new(pause_registry: Option<ElicitationPauseRegistry>) -> Self {
        Self {
            current: Arc::default(),
            dispatch_started: Arc::default(),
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
            CancelledNotificationParam::new(Some(id.clone()), Some(reason.to_string())),
        ));
        // Requested, written to the transport and expired are separate
        // observations. None is a remote acknowledgement or replay permission;
        // the caller's completion-unknown result stands in every case.
        let (_pending, outstanding) = PendingCancellationDelivery::begin();
        let requested = Instant::now();
        tracing::debug!(%id, reason, outstanding, "MCP request cancellation requested");
        match time::timeout(CANCELLATION_DELIVERY_MAX, service.send_notification(notification)).await {
            Ok(Ok(())) => tracing::debug!(
                %id,
                reason,
                elapsed = ?requested.elapsed(),
                "MCP request cancellation written to transport; remote outcome unknown"
            ),
            Ok(Err(error)) => warn!("failed to send MCP request cancellation: {error}"),
            Err(_) => {
                // A frame already queued may still be written later. Closing the
                // transport would fail unrelated in-flight calls on this service,
                // so only gate the next tools/call on the existing liveness ping.
                if self.pause_registry.is_some() {
                    let mut liveness = service
                        .service()
                        .liveness()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !liveness.suspect {
                        liveness.mark_timeout();
                    }
                }
                warn!(
                    %id,
                    reason,
                    outstanding,
                    bound = ?CANCELLATION_DELIVERY_MAX,
                    "MCP request cancellation not written to transport within its bound; remote outcome unknown"
                );
            }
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
    // A transport error or future drop from here does not prove no send.
    tracker.dispatch_started.store(true, Ordering::Release);
    if let Some(attempted) = attempted {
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

fn supports_input_rounds(service: &RunningClientService) -> bool {
    service
        .peer()
        .peer_info()
        .is_some_and(|info| info.protocol_version >= ProtocolVersion::V_2026_07_28)
}

async fn prepare_tracked_input_round(
    service: &RunningClientService,
    tracker: &OperationRequestTracker,
    result: InputRequiredResult,
    state_only_rounds: &mut usize,
) -> std::result::Result<(Option<InputResponses>, Option<String>), service::ServiceError> {
    // A local MRTR elicitation may wait for the user even when there is
    // no pending wire request. Use the same active-time accounting.
    let _pause_registration = tracker
        .pause_registry
        .as_ref()
        .map(|registry| registry.register(tracker.pause_state.clone()));
    service
        .prepare_input_required_retry(result, state_only_rounds)
        .await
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

/// MCP client implemented on top of the official `rmcp` SDK.
/// https://github.com/modelcontextprotocol/rust-sdk
pub struct RmcpClient {
    state: Mutex<ClientState>,
    stdio_process: StdioServerProcessHandle,
    elicitation_pause_state: ElicitationPauseRegistry,
}

impl RmcpClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn new_stdio_client(
        environment: &Environment,
        fallback_cwd: PathBuf,
        program: String,
        args: Vec<String>,
        env: Option<HashMap<String, String>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<LegacyAppPathString>,
        startup_deadline: Instant,
    ) -> Result<Self> {
        let transport = ExecutorStdioServerLauncher {
            environment,
            fallback_cwd,
        }
        .launch(program, args, env, env_vars, cwd, startup_deadline)
        .await?;
        let stdio_process = transport.process_handle();

        Ok(Self {
            state: Mutex::new(ClientState::Connecting { transport: Box::new(transport) }),
            stdio_process,
            elicitation_pause_state: ElicitationPauseRegistry::default(),
        })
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
        self.initialize_with_notifications_with_budget(
            params,
            timeout.map(InitializeBudget::from_timeout).transpose()?,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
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
    ) -> Result<InitializeResult> {
        self.initialize_with_notifications_with_budget(
            params,
            timeout.map(InitializeBudget::from_timeout).transpose()?,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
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
    ) -> Result<InitializeResult> {
        self.initialize_with_notifications_with_budget(
            params,
            Some(InitializeBudget { deadline, timeout }),
            send_elicitation,
            send_progress,
            send_tool_list_changed,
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
    ) -> Result<InitializeResult> {
        let client_service = ElicitationClientService::new(
            params,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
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
            (*transport, InitializationAttempt(active))
        };

        let service =
            Self::connect_pending_transport(pending_transport, client_service, budget).await?;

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
            let mut guard = InitializeBudget::observe(budget, self.state.lock()).await?;
            if matches!(*guard, ClientState::Closed) {
                return Err(anyhow!("MCP client is shut down"));
            }
            *guard = ClientState::Ready { service };
        }

        Ok(initialize_result)
    }

    /// Reports active time so paged discovery can share one timeout budget.
    pub async fn list_tools_with_timing(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<(ListToolsResult, Duration)> {
        self.run_service_operation_with_timing(
            "tools/list",
            timeout,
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
        .await
    }

    pub async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourcesResult> {
        let result = self
            .run_service_operation_with_timing("resources/list", timeout, move |service, tracker| {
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
        result.map(|(page, _)| page)
    }

    pub async fn list_resource_templates(
        &self,
        params: Option<PaginatedRequestParams>,
        timeout: Option<Duration>,
    ) -> Result<ListResourceTemplatesResult> {
        let result = self
            .run_service_operation_with_timing(
                "resources/templates/list",
                timeout,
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
        result.map(|(page, _)| page)
    }

    pub async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        timeout: Option<Duration>,
    ) -> Result<ReadResourceResult> {
        self.run_service_operation("resources/read", timeout, move |service, tracker| {
            let mut params = params.clone();
            async move {
                let mut state_only_rounds = 0;
                for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
                    let result = send_tracked_request(
                        service.clone(),
                        tracker.clone(),
                        ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params.clone())),
                        service::PeerRequestOptions::no_options(),
                    )
                    .await?;
                    match result {
                        ServerResult::ReadResourceResult(result) => return Ok(result),
                        ServerResult::InputRequiredResult(result)
                            if supports_input_rounds(&service) =>
                        {
                            if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
                                break;
                            }
                            (params.input_responses, params.request_state) =
                                prepare_tracked_input_round(
                                    &service,
                                    &tracker,
                                    result,
                                    &mut state_only_rounds,
                                )
                                .await?;
                        }
                        _ => return Err(service::ServiceError::UnexpectedResponse),
                    }
                }
                Err(service::ServiceError::InputRequiredRoundsExceeded {
                    max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
                })
            }
            .boxed()
        })
        .await
    }

    pub async fn call_tool(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
    ) -> Result<CallToolResult> {
        self.call_tool_observed(name, arguments, meta, timeout, ToolCallObservation::default()).await
    }

    /// Report conservative dispatch admission and preserve cancellation custody.
    pub async fn call_tool_observed(
        &self,
        name: String,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        timeout: Option<Duration>,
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
        let setup = self.confirm_liveness_after_timeout(timeout);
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
        let preparing_continuation = AtomicBool::new(false);
        let in_continuation = &preparing_continuation;
        let result = self
            .run_service_operation_with_timing(
                "tools/call",
                active_timeout,
                move |service, tracker| {
                    let mut rmcp_params = rmcp_params.clone();
                    let meta = meta.clone();
                    async move {
                        let _wall_guard =
                            observation.wall_timed_out.map(|expired| WallTimeoutGuard {
                                expired,
                                tracker: tracker.clone(),
                            });
                        let mut state_only_rounds = 0;
                        for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
                            let mut options = service::PeerRequestOptions::no_options();
                            options.meta = meta.clone();
                            let result = send_tracked_request_observed(
                                service.clone(),
                                tracker.clone(),
                                ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                                    rmcp_params.clone(),
                                )),
                                options,
                                Some(attempted),
                                if round == 0 { observation.on_dispatch } else { None },
                            )
                            .await?;
                            match CallToolResponse::try_from(result)? {
                                CallToolResponse::Complete(result) => return Ok(result),
                                CallToolResponse::InputRequired(result)
                                    if supports_input_rounds(&service) =>
                                {
                                    in_continuation.store(true, Ordering::Release);
                                    if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
                                        break;
                                    }
                                    (rmcp_params.input_responses, rmcp_params.request_state) =
                                        prepare_tracked_input_round(
                                            &service,
                                            &tracker,
                                            result,
                                            &mut state_only_rounds,
                                        )
                                        .await?;
                                    in_continuation.store(false, Ordering::Release);
                                }
                                // This client does not advertise the Tasks extension.
                                _ => return Err(service::ServiceError::UnexpectedResponse),
                            }
                        }
                        Err(service::ServiceError::InputRequiredRoundsExceeded {
                            max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
                        })
                    }
                    .boxed()
                },
            )
            .await;
        result.map(|(result, _)| result).map_err(|source| {
            // A reply of the wrong type (including an undeclared task or
            // continuation) is not a completion receipt. Keep this call owned
            // and do not treat the unexpected response as safe to resubmit.
            let received_terminal_error = !preparing_continuation.load(Ordering::Acquire)
                && matches!(
                    operation_service_error(&source),
                    Some(rmcp::service::ServiceError::McpError(_))
                );
            if attempted.load(Ordering::Acquire) && !received_terminal_error && !is_timeout_error(&source) {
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
    ) -> Result<()> {
        let service = self.service().await?;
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
                let epoch = state.epoch;
                let liveness = Arc::clone(&liveness);
                tokio::spawn(async move {
                    let outcome = Self::run_liveness_probe(service).await;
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

    async fn run_liveness_probe(service: Arc<RunningClientService>) -> LivenessProbeOutcome {
        let tracker = OperationRequestTracker::new(None);
        let mut cancel = OperationCancellationGuard::new(tracker.clone());
        let ping = send_tracked_request(
            service,
            tracker,
            ClientRequest::PingRequest(PingRequest {
                method: Default::default(),
                extensions: Default::default(),
            }),
            rmcp::service::PeerRequestOptions::no_options(),
        );
        match time::timeout(LIVENESS_PROBE_MAX, ping).await {
            Ok(result) => {
                cancel.disarm();
                match result {
                    Ok(_) | Err(rmcp::service::ServiceError::McpError(_)) => {
                        LivenessProbeOutcome::Responsive
                    }
                    Err(rmcp::service::ServiceError::Timeout { .. }) => LivenessProbeOutcome::TimedOut,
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
        self.run_service_operation(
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
        .await
    }

    pub async fn send_custom_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<ServerResult> {
        self.run_service_operation(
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
        .await
    }

    async fn service(&self) -> Result<Arc<RunningClientService>> {
        let guard = self.state.lock().await;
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

    /// Ask the MCP transport to close gracefully and release a reaped stdio root.
    pub async fn shutdown(&self) -> Result<()> {
        let previous_state = {
            let mut guard = self.state.lock().await;
            std::mem::replace(&mut *guard, ClientState::Closed)
        };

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

        self.stdio_process.terminate().await?;
        Ok(())
    }

    /// Force-close the process tree after the manager-wide grace period expires.
    pub async fn force_shutdown(&self) {
        if let Err(error) = self.stdio_process.terminate().await {
            warn!("failed to terminate MCP stdio server process: {error}");
        }
    }

    async fn connect_pending_transport(
        transport: ExecutorProcessTransport,
        client_service: ElicitationClientService,
        budget: Option<InitializeBudget>,
    ) -> Result<Arc<RunningClientService>> {
        if let Some(budget) = budget {
            budget.ensure_open()?;
        }
        let service = InitializeBudget::observe(
            budget,
            service::serve_client(client_service, transport),
        )
        .await?
        .map_err(|source| HandshakeError { source })?;

        // rmcp 3 caches responses and serves stale ones on errors by default;
        // keep every request fresh, as with rmcp 1.x.
        InitializeBudget::observe(
            budget,
            service
                .peer()
                .set_response_cache_config(ClientCacheConfig::disabled()),
        )
        .await?;
        Ok(Arc::new(service))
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
        self.run_service_operation_with_timing(label, timeout, operation)
            .await
            .map(|(result, _)| result)
    }

    async fn run_service_operation_with_timing<T, F, Fut>(
        &self,
        label: &str,
        timeout: Option<Duration>,
        operation: F,
    ) -> Result<(T, Duration)>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let tracker = OperationRequestTracker::new(Some(self.elicitation_pause_state.clone()));
        let started = tracker.pause_state.timing.borrow().active_time();
        let mut cancellation_guard = OperationCancellationGuard::new(tracker.clone());
        let operation_future =
            self.run_tracked_service_operation(tracker.clone(), operation);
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
                    tracker.mark_pending_timeout();
                    let dispatch_started = tracker.dispatch_started.load(Ordering::Acquire);
                    let tracker = tracker.clone();
                    tokio::spawn(async move {
                        tracker.cancel_current("request timeout").await;
                    });
                    Err(ClientOperationError::Timeout {
                        label: label.to_string(),
                        duration,
                        completion_unknown: label == "tools/call" && dispatch_started,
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

    async fn run_tracked_service_operation<T, F, Fut>(
        &self,
        tracker: OperationRequestTracker,
        operation: F,
    ) -> Result<T>
    where
        F: Fn(Arc<RunningClientService>, OperationRequestTracker) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, rmcp::service::ServiceError>>,
    {
        let service = self.service().await?;
        Ok(operation(service, tracker).await.map_err(ClientOperationError::from)?)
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

