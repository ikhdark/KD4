use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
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
use rmcp::model::ElicitRequestParams;
use rmcp::model::ElicitResult;
use rmcp::model::ElicitationAction;
use rmcp::model::InitializeRequestParams;
use rmcp::model::InitializeResult;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::RequestId;
use rmcp::model::RequestParamsMeta;
use rmcp::service::ClientCacheConfig;
use rmcp::service::RoleClient;
use rmcp::service::RunningService;
use rmcp::service;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::time;
use tokio::time::Instant;
use tracing::instrument;
use tracing::warn;

use crate::elicitation_client_service::ElicitationClientService;
use crate::elicitation_timing::ElicitationPauseRegistry;
use crate::executor_process_transport::ExecutorProcessTransport;
use crate::executor_process_transport::StdioServerProcessHandle;
use crate::stdio_server_launcher::ExecutorStdioServerLauncher;

mod operations;

pub(crate) use operations::SessionLiveness;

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

/// Optional observations owned by the tool-call caller.
#[derive(Clone, Copy, Default)]
pub struct ToolCallObservation<'a> {
    pub wall_timed_out: Option<&'a AtomicBool>,
    /// Set before handing the request to the transport; not a wire receipt.
    pub dispatch_started: Option<&'a AtomicBool>,
    /// Called at the same pre-transport boundary, even if the call is later cancelled.
    pub on_dispatch: Option<&'a (dyn Fn() + Sync)>,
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
}
