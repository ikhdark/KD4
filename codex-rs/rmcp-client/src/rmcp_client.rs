//! The MCP client's connection state and initialization.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_config::types::McpServerEnvVar;
use codex_utils_path_uri::ApiPathString;
use futures::future::BoxFuture;
use rmcp::model::InitializeRequestParams;
use rmcp::model::InitializeResult;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::RequestId;
use rmcp::service::ClientCacheConfig;
use rmcp::service::RoleClient;
use rmcp::service::RunningService;
use rmcp::service;
use tokio::sync::Mutex;
use tokio::time;
use tokio::time::Instant;
use tracing::instrument;
use tracing::warn;

use crate::elicitation_client_service::ElicitationClientService;
use crate::elicitation_timing::ElicitationPauseRegistry;
use crate::stdio_process_transport::StderrTail;
use crate::stdio_process_transport::StdioProcessTransport;
use crate::stdio_process_transport::StdioServerProcessHandle;
use crate::stdio_server_launcher::StdioServerLauncher;

mod elicitation_types;
mod operation_error;
mod operations;

pub(crate) use operations::SessionLiveness;
pub use elicitation_types::Elicitation;
pub use elicitation_types::ElicitationResponse;
pub use operation_error::is_terminal_tool_error;
pub use operation_error::is_timeout_error;
pub use operation_error::is_transport_failure;
use operation_error::ClientOperationError;
use operation_error::operation_service_error;

const CLIENT_SHUT_DOWN: &str = "MCP client is shut down";
const SERVER_INFO_MISSING: &str = "handshake succeeded but server info was missing";

enum ClientState {
    Connecting { transport: Box<StdioProcessTransport> },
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

/// Optional observations owned by the tool-call caller.
#[derive(Clone, Copy, Default)]
pub struct ToolCallObservation<'a> {
    /// Recheck authority after setup and before every transport handoff.
    pub allow_dispatch: Option<&'a (dyn Fn() -> bool + Sync)>,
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

    async fn observe<T>(budget: Self, operation: impl Future<Output = T>) -> Result<T> {
        budget.ensure_open()?;
        let result = time::timeout_at(budget.deadline, operation)
            .await
            .map_err(|_| budget.timeout_error())?;
        // Tokio can return a ready inner result even when the deadline is due.
        budget.ensure_open()?;
        Ok(result)
    }
}

type RunningClientService = RunningService<RoleClient, ElicitationClientService>;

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
    stderr_tail: StderrTail,
    elicitation_pause_state: ElicitationPauseRegistry,
}

impl RmcpClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn new_stdio_client(
        fallback_cwd: PathBuf,
        program: String,
        args: Vec<String>,
        env: Option<HashMap<String, String>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<ApiPathString>,
        startup_deadline: Instant,
    ) -> Result<Self> {
        let transport = StdioServerLauncher { fallback_cwd }
        .launch(program, args, env, env_vars, cwd, startup_deadline)
        .await?;
        let stdio_process = transport.process_handle();
        let stderr_tail = transport.stderr_tail();

        Ok(Self {
            state: Mutex::new(ClientState::Connecting { transport: Box::new(transport) }),
            stdio_process,
            stderr_tail,
            elicitation_pause_state: ElicitationPauseRegistry::default(),
        })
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
        let budget = InitializeBudget { deadline, timeout };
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
                ClientState::Closed => return Err(anyhow!(CLIENT_SHUT_DOWN)),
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
            .ok_or_else(|| anyhow!(SERVER_INFO_MISSING))?;
        // The `initialize` handshake always reports the server implementation.
        let server_info = peer_info
            .server_info
            .clone()
            .ok_or_else(|| anyhow!(SERVER_INFO_MISSING))?;
        let mut initialize_result = InitializeResult::new(peer_info.capabilities.clone())
            .with_protocol_version(peer_info.protocol_version.clone())
            .with_server_info(server_info);
        initialize_result.instructions = peer_info.instructions.clone();
        initialize_result.meta = peer_info.meta.clone();

        {
            let mut guard = InitializeBudget::observe(budget, self.state.lock()).await?;
            if matches!(*guard, ClientState::Closed) {
                return Err(anyhow!(CLIENT_SHUT_DOWN));
            }
            *guard = ClientState::Ready { service };
        }

        Ok(initialize_result)
    }

    /// The newest stderr text of the server, for the user who reads why it did not start.
    pub fn stderr_tail(&self) -> Option<String> {
        self.stderr_tail.text()
    }

    async fn service(&self) -> Result<Arc<RunningClientService>> {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Ready { service, .. } => Ok(Arc::clone(service)),
            ClientState::Connecting { .. } | ClientState::Initializing(_) => {
                Err(anyhow!("MCP client not initialized"))
            }
            ClientState::Closed => Err(anyhow!(CLIENT_SHUT_DOWN)),
        }
    }

    /// Live service health is independent of the original initialization result.
    pub async fn is_healthy(&self) -> bool {
        self.service()
            .await
            .is_ok_and(|service| !service.is_closed() && !service.is_transport_closed())
    }

    pub fn is_idle(&self) -> bool {
        self.elicitation_pause_state.is_idle()
    }

    /// This session cannot serve another call: it is closed, or silent while nothing is in flight.
    pub async fn is_lost(&self) -> bool {
        if !self.is_healthy().await {
            return true;
        }
        let Ok(service) = self.service().await else {
            return true;
        };
        self.is_idle()
            && service
                .service()
                .liveness()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_silent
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
        transport: StdioProcessTransport,
        client_service: ElicitationClientService,
        budget: InitializeBudget,
    ) -> Result<Arc<RunningClientService>> {
        budget.ensure_open()?;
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
