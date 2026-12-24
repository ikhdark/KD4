//! RMCP client lifecycle for MCP server connections.
//!
//! This module owns process startup and initialization. [`tool_catalog`] owns
//! discovery, schema validators and catalog refresh for each client.
//! Higher-level aggregation and resource/tool APIs live in
//! [`crate::connection_manager`].

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use crate::connection_manager::DeferredCatalogRegistration;
use crate::connection_manager::LiveDeferredCatalog;
use crate::connection_manager::McpDiagnostics;
use crate::connection_manager::record_mcp_diagnostic;
use crate::elicitation::ElicitationRequestManager;
use crate::mcp::ToolPluginProvenance;
use crate::runtime::McpRuntimeContext;
use crate::runtime::emit_duration;
use crate::tools::ToolFilter;
use crate::tools::filter_tools;
use anyhow::Result;
use anyhow::anyhow;
use arc_swap::ArcSwap;
use async_channel::Sender;
use codex_async_utils::CancelErr;
use codex_async_utils::OrCancelExt;
use codex_config::McpServerConfig;
use codex_protocol::mcp::decode_tool_call_progress_token;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpToolCallProgressEvent;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::SendProgress;
use codex_rmcp_client::SendToolListChanged;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use rmcp::model::ClientCapabilities;
use rmcp::model::ElicitationCapability;
use rmcp::model::Implementation;
use rmcp::model::InitializeRequestParams;
use rmcp::model::JsonObject;
use rmcp::model::NumberOrString;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::ProtocolVersion;
use tokio::sync::oneshot;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::instrument;
use tracing::warn;

mod tool_catalog;

pub(crate) use tool_catalog::NegotiatedCatalog;
use tool_catalog::ToolDiscoveryTimeout;
use tool_catalog::list_tools_for_session_uncached;
use tool_catalog::negotiated_catalog;
use tool_catalog::spawn_tool_catalog_refresh_worker;

const MCP_SERVER_NAME_PATTERN: &str = "^[a-zA-Z0-9_-]+$";

/// MCP server capability indicating that Codex should include [`SandboxState`]
/// in tool-call request `_meta` under this key.
pub const MCP_SANDBOX_STATE_META_CAPABILITY: &str = "codex/sandbox-state-meta";
pub const OPENAI_FORM_CAPABILITY: &str = "openai/form";

pub(crate) const MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.duration_ms";
const MCP_TOOLS_FETCH_UNCACHED_ATTEMPT_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.attempt.duration_ms";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationOutcome {
    Cancelled,
    Success,
    Error,
}

impl DurationOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// An unfinished observer was dropped. Record that separately from terminal
/// errors; neither should disappear from latency accounting.
pub(crate) struct McpDuration<const N: usize> {
    metric: &'static str,
    start: Instant,
    tags: [(&'static str, &'static str); N],
    outcome: DurationOutcome,
}

impl<const N: usize> McpDuration<N> {
    pub(crate) fn new(metric: &'static str, tags: [(&'static str, &'static str); N]) -> Self {
        Self {
            metric,
            start: Instant::now(),
            tags,
            outcome: DurationOutcome::Cancelled,
        }
    }

    pub(crate) fn finish<T, E>(mut self, result: &Result<T, E>) {
        self.outcome = if result.is_ok() { DurationOutcome::Success } else { DurationOutcome::Error };
    }
}

impl<const N: usize> Drop for McpDuration<N> {
    fn drop(&mut self) {
        let mut tags = self.tags.to_vec();
        tags.push(("outcome", self.outcome.as_str()));
        emit_duration(self.metric, self.start.elapsed(), &tags);
    }
}

pub(crate) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

fn make_progress_sender(
    tx_event: Sender<Event>,
    diagnostics: Option<McpDiagnostics>,
) -> SendProgress {
    Box::new(move |params: ProgressNotificationParam| {
        let tx_event = tx_event.clone();
        let diagnostics = diagnostics.clone();
        async move {
            let NumberOrString::String(token) = &params.progress_token.0 else {
                return;
            };
            let Some((turn_id, item_id)) = decode_tool_call_progress_token(token) else {
                return;
            };
            let message = params.message.unwrap_or_else(|| match params.total {
                Some(total) => format!("MCP tool progress: {}/{total}", params.progress),
                None => format!("MCP tool progress: {}", params.progress),
            });
            let event = Event {
                id: turn_id,
                msg: EventMsg::McpToolCallProgress(McpToolCallProgressEvent {
                    call_id: item_id,
                    message,
                    progress: Some(params.progress),
                    total: params.total,
                }),
            };
            record_mcp_diagnostic(diagnostics.as_ref(), &event, None, SystemTime::now()).await;
            crate::event_queue::offer_optional_event(&tx_event, event);
        }
        .boxed()
    })
}

#[derive(Clone)]
pub(crate) struct ManagedClient {
    pub(crate) client: Arc<RmcpClient>,
    pub(crate) catalog: Arc<ArcSwap<NegotiatedCatalog>>,
    tool_catalog_refresh: Sender<()>,
    live_deferred_catalog: Option<Arc<LiveDeferredCatalog>>,
    catalog_refresh_cancel: CancellationToken,
    pub(crate) tool_filter: ToolFilter,
    pub(crate) tool_timeout: Duration,
}

impl ManagedClient {
    pub(crate) fn current_catalog(&self) -> Option<Arc<NegotiatedCatalog>> {
        (!self.catalog_refresh_cancel.is_cancelled()).then(|| self.catalog.load_full())
    }
}

// Tool schemas are server-controlled. Local references are supported, but
// compiling a contract cannot fetch external content.
pub(crate) struct NoExternalSchemaRetrieval;

impl jsonschema::Retrieve for NoExternalSchemaRetrieval {
    fn retrieve(
        &self,
        _uri: &jsonschema::Uri<String>,
    ) -> std::result::Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("external MCP output schema references are not supported".into())
    }
}

pub(crate) type ManagedClientFuture =
    Shared<BoxFuture<'static, Result<ManagedClient, StartupOutcomeError>>>;

struct ManagedClientStartup {
    server_name: String,
    server: McpServerConfig,
    tx_event: Sender<Event>,
    diagnostics: Option<McpDiagnostics>,
    elicitation_requests: ElicitationRequestManager,
    runtime_context: McpRuntimeContext,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    tool_catalog_revision: Arc<AtomicU64>,
    cancel_token: CancellationToken,
    provenance: Arc<ToolPluginProvenance>,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    startup_complete: Arc<AtomicBool>,
    discover_tools: bool,
}

impl ManagedClientStartup {
    fn start(self) -> ManagedClientFuture {
        let Self {
            server_name,
            server,
            tx_event,
            diagnostics,
            elicitation_requests,
            runtime_context,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_catalog_revision,
            cancel_token,
            provenance,
            deferred_registration,
            startup_complete,
            discover_tools,
        } = self;
        let tool_filter = ToolFilter::from_config(&server);
        let cancel_token_for_fut = cancel_token;
        async move {
            let outcome = match async {
                if !provenance.admits(&server_name) {
                    return Err(StartupOutcomeError::Cancelled);
                }
                if let Err(error) = validate_mcp_server_name(&server_name) {
                    return Err(StartupOutcomeError::InvalidConfiguration {
                        error: error.to_string(),
                    });
                }

                let startup_timeout = server.startup_timeout_sec
                    .unwrap_or(DEFAULT_STARTUP_TIMEOUT);
                let constructor_server_name = server_name.clone();
                let constructor_server = server.clone();
                let (client, startup_deadline, adopt) = construct_with_startup_budget(
                    startup_timeout,
                    move |startup_deadline| async move {
                        make_rmcp_client(
                            &constructor_server_name,
                            constructor_server,
                            runtime_context,
                            startup_deadline,
                        )
                        .await
                    },
                )
                .await?;
                let client = start_server_task(
                    server_name,
                    client,
                    StartServerTaskParams {
                        startup_deadline,
                        startup_timeout,
                        tool_timeout: server.tool_timeout_sec
                            .unwrap_or(DEFAULT_TOOL_TIMEOUT),
                        tool_filter,
                        tx_event,
                        diagnostics,
                        elicitation_requests,
                        client_elicitation_capability,
                        supports_openai_form_elicitation,
                        tool_catalog_revision: Arc::clone(&tool_catalog_revision),
                        discover_tools,
                        catalog_refresh_cancel: cancel_token_for_fut.child_token(),
                        deferred_registration,
                    },
                )
                .await?;
                let _ = adopt.send(());
                Ok(client)
            }
            .or_cancel(&cancel_token_for_fut)
            .await
            {
                Ok(result) => result,
                Err(CancelErr::Cancelled) => Err(StartupOutcomeError::Cancelled),
            };
            if let Ok(client) = &outcome
                && let Some(catalog) = &client.live_deferred_catalog
            {
                catalog.register();
            }
            startup_complete.store(true, Ordering::Release);
            outcome
        }
        .in_current_span()
        .boxed()
        .shared()
    }
}

#[derive(Clone)]
pub(crate) struct AsyncManagedClient {
    pub(crate) approval_incarnation: u64,
    pub(crate) client: ManagedClientFuture,
    pub(crate) tool_filter: ToolFilter,
    catalog_invalidated: Arc<AtomicBool>,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    pub(crate) startup_complete: Arc<AtomicBool>,
    pub(crate) tool_plugin_provenance: Arc<ToolPluginProvenance>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) manager_owners: Arc<AtomicUsize>,
    pub(crate) manager_lease: Arc<std::sync::Mutex<Option<bool>>>,
    /// Catalog of an identical server already started in this process. A
    /// deferred client advertises it and starts only for an actual operation.
    deferred_catalog: Option<Arc<crate::connection_manager::BorrowedDeferredCatalog>>,
    deferred_revoked: Arc<AtomicBool>,
    // A ready RMCP service can terminate but is never reopened in place.
    catalog_transport_closed: Arc<OnceLock<()>>,
    revision: Arc<AtomicU64>,
    startup_driver: Arc<OnceLock<()>>,
}

impl AsyncManagedClient {
    pub(crate) fn with_deferred_catalog(
        mut self,
        catalog: Arc<crate::connection_manager::BorrowedDeferredCatalog>,
    ) -> Self {
        self.deferred_catalog = Some(catalog);
        self
    }

    /// Deferred and not yet started: the cached catalog stands in for discovery.
    pub(crate) fn is_deferred_unstarted(&self) -> bool {
        self.startup_driver.get().is_none() && self.deferred_snapshot().is_some()
    }

    pub(crate) fn deferred_snapshot(&self) -> Option<&NegotiatedCatalog> {
        let borrowed = self.deferred_catalog.as_ref()?;
        if self.startup_complete.load(Ordering::Acquire) || self.deferred_revoked.load(Ordering::Acquire) {
            return None;
        }
        if let Some(snapshot) = borrowed.current() {
            return Some(snapshot);
        }
        self.revoke_deferred_snapshot();
        None
    }

    fn revoke_deferred_snapshot(&self) {
        if self.deferred_catalog.is_some()
            && !self.deferred_revoked.swap(true, Ordering::AcqRel)
        {
            self.revision.fetch_add(1, Ordering::AcqRel);
            self.drive_startup();
        }
    }

    fn drive_startup(&self) {
        self.startup_driver.get_or_init(|| {
            let startup = self.client.clone();
            tokio::spawn(async move {
                let _ = startup.await;
            });
        });
    }

    pub(crate) fn next_approval_incarnation() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    // Keep this constructor flat so the startup inputs remain readable at the
    // single call site instead of introducing a one-off params wrapper.
    #[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        server_name: String,
        server: McpServerConfig,
        cancel_token: CancellationToken,
        tx_event: Sender<Event>,
        startup_diagnostics: Option<McpDiagnostics>,
        elicitation_requests: ElicitationRequestManager,
        tool_plugin_provenance: Arc<ToolPluginProvenance>,
        runtime_context: McpRuntimeContext,
        client_elicitation_capability: ElicitationCapability,
        supports_openai_form_elicitation: bool,
        tool_catalog_revision: Arc<AtomicU64>,
        discover_tools: bool,
        deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    ) -> Self {
        let tool_filter = ToolFilter::from_config(&server);
        let startup_complete = Arc::new(AtomicBool::new(false));
        let client = ManagedClientStartup {
            server_name,
            server,
            tx_event,
            diagnostics: startup_diagnostics,
            elicitation_requests,
            runtime_context,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_catalog_revision: Arc::clone(&tool_catalog_revision),
            cancel_token: cancel_token.clone(),
            provenance: Arc::clone(&tool_plugin_provenance),
            deferred_registration: deferred_registration.clone(),
            startup_complete: Arc::clone(&startup_complete),
            discover_tools,
        }.start();

        Self {
            client,
            approval_incarnation: Self::next_approval_incarnation(),
            tool_filter,
            startup_complete,
            catalog_invalidated: Arc::new(AtomicBool::new(false)),
            deferred_registration,
            tool_plugin_provenance,
            cancel_token,
            manager_owners: Arc::new(AtomicUsize::new(1)),
            manager_lease: Arc::new(std::sync::Mutex::new(None)),
            deferred_catalog: None,
            deferred_revoked: Arc::new(AtomicBool::new(false)),
            catalog_transport_closed: Arc::new(OnceLock::new()),
            revision: tool_catalog_revision,
            startup_driver: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn retain_for_manager(&self) -> Option<Self> {
        self.manager_owners.try_update(Ordering::AcqRel, Ordering::Acquire, |owners| {
            if owners == 0 || self.cancel_token.is_cancelled() { None } else { owners.checked_add(1) }
        }).ok()?;
        let mut retained = self.clone();
        retained.manager_lease = Arc::new(std::sync::Mutex::new(None));
        Some(retained)
    }

    fn release_manager(&self) -> bool {
        let mut lease = self.manager_lease.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(last_owner) = *lease { return last_owner; }
        let last_owner = self.manager_owners
            .try_update(Ordering::AcqRel, Ordering::Acquire, |owners| {
                owners.checked_sub(1)
            })
            .is_ok_and(|previous| previous == 1);
        *lease = Some(last_owner);
        last_owner
    }

    pub(crate) fn release_manager_without_shutdown(&self) {
        if self.release_manager() {
            self.cancel_token.cancel();
        }
    }

    pub(crate) async fn initial_startup_result(&self) -> Result<(), StartupOutcomeError> {
        self.drive_startup();
        let initial = self.client.clone().await;
        if let Ok(client) = &initial {
            self.refresh_catalog_if_invalidated(client);
        }
        initial.map(|_| ())
    }

    pub(crate) async fn client(&self) -> Result<ManagedClient, StartupOutcomeError> {
        self.drive_startup();
        let client = self.client.clone().await?;
        self.refresh_catalog_if_invalidated(&client);
        Ok(client)
    }

    pub(crate) fn invalidate_tool_catalog(&self) {
        if let Some(registration) = &self.deferred_registration {
            registration.invalidate();
        }
        self.catalog_invalidated.store(true, Ordering::Release);
        self.revoke_deferred_snapshot();
        if let Some(Ok(client)) = self.client.peek() {
            self.refresh_catalog_if_invalidated(client);
        }
        // Otherwise client() forwards this request after startup completes.
    }

    fn refresh_catalog_if_invalidated(&self, client: &ManagedClient) {
        if self.catalog_invalidated.swap(false, Ordering::AcqRel) {
            // Full means a refresh is already queued; the existing worker owns
            // retries and notifications received while discovery is in flight.
            let _ = client.tool_catalog_refresh.try_send(());
        }
    }

    pub(crate) async fn client_for_operation(&self) -> Result<ManagedClient, StartupOutcomeError> {
        if self.cancel_token.is_cancelled() {
            return Err(StartupOutcomeError::Cancelled);
        }
        self.client().await
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        if !self.release_manager() {
            return Ok(());
        }
        self.cancel_token.cancel();
        match self.client().await {
            Ok(client) => client.client.shutdown().await,
            Err(StartupOutcomeError::Cancelled) => Ok(()),
            Err(error) => {
                warn!("failed to initialize MCP client during shutdown: {error:#}");
                Ok(())
            }
        }
    }

    pub(crate) async fn force_shutdown(&self) {
        if !self.release_manager() {
            return;
        }
        self.cancel_token.cancel();
        match self.client().await {
            Ok(client) => client.client.force_shutdown().await,
            Err(StartupOutcomeError::Cancelled) => {}
            Err(error) => {
                warn!("failed to initialize MCP client during forced shutdown: {error:#}");
            }
        }
    }

    pub(crate) fn has_deferred_tools(&self) -> bool {
        self.deferred_snapshot().is_some()
    }

    /// Invalidate snapshots when a previously ready transport closes. Reading
    /// the settled startup outcome must not drive optional or deferred startup.
    pub(crate) async fn observe_catalog_transport_health(&self) {
        if self.catalog_transport_closed.get().is_none()
            && let Some(Ok(managed)) = self.client.peek()
            && !managed.client.is_healthy().await
        {
            self.catalog_transport_closed.get_or_init(|| {
                self.revision.fetch_add(1, Ordering::AcqRel);
            });
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum StartupOutcomeError {
    #[error("MCP startup cancelled")]
    Cancelled,
    #[error("MCP startup failed: {error}")]
    InvalidConfiguration { error: String },
    // We can't store the original error here because anyhow::Error doesn't implement
    // `Clone`.
    #[error("MCP startup failed: {error}")]
    Failed {
        error: String,
        is_timeout: bool,
    },
}

impl StartupOutcomeError {
    pub(crate) fn is_timeout(&self) -> bool {
        match self {
            Self::Cancelled | Self::InvalidConfiguration { .. } => false,
            Self::Failed { is_timeout, .. } => *is_timeout,
        }
    }
}

impl From<anyhow::Error> for StartupOutcomeError {
    fn from(error: anyhow::Error) -> Self {
        let is_timeout = codex_rmcp_client::is_timeout_error(&error)
            || error.downcast_ref::<ToolDiscoveryTimeout>().is_some();
        Self::Failed {
            error: error.to_string(),
            is_timeout,
        }
    }
}

pub(crate) fn is_valid_mcp_server_name(server_name: &str) -> bool {
    !server_name.is_empty()
        && server_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn validate_mcp_server_name(server_name: &str) -> Result<()> {
    if !is_valid_mcp_server_name(server_name) {
        return Err(anyhow!(
            "Invalid MCP server name '{server_name}': must match pattern {MCP_SERVER_NAME_PATTERN}"
        ));
    }
    Ok(())
}

const MCP_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Keep launch ownership across a cancelled or timed-out observer. Retire
/// the returned process if its observer no longer adopts it.
async fn construct_with_startup_budget<C, F>(
    budget: Duration,
    constructor: C,
) -> Result<(Arc<RmcpClient>, TokioInstant, oneshot::Sender<()>), StartupOutcomeError>
where
    C: FnOnce(TokioInstant) -> F + Send + 'static,
    F: Future<Output = Result<RmcpClient, StartupOutcomeError>> + Send + 'static,
{
    let deadline = TokioInstant::now() + budget;
    let timed_out = || StartupOutcomeError::Failed {
        error: format!("MCP client construction exceeded startup timeout of {budget:?}"),
        is_timeout: true,
    };
    let (offer, observation) = oneshot::channel();
    let (adopt, adoption) = oneshot::channel();
    tokio::spawn(async move {
        if TokioInstant::now() >= deadline || offer.is_closed() {
            return;
        }
        match constructor(deadline).await {
            Ok(client) => {
                let client = Arc::new(client);
                if offer.send(Ok(Arc::clone(&client))).is_ok() && adoption.await.is_ok() {
                    return;
                }
                if let Err(error) = retire_rmcp_client(&client).await {
                    warn!(%error, "MCP client construction owner could not confirm retirement");
                }
            }
            Err(error) => {
                let _ = offer.send(Err(error));
            }
        }
    });
    let result = tokio::time::timeout_at(deadline, observation).await;
    if TokioInstant::now() >= deadline {
        return Err(timed_out());
    }
    let client = result
        .map_err(|_| timed_out())?
        .map_err(|error| StartupOutcomeError::from(anyhow!(error)))??;
    Ok((client, deadline, adopt))
}

/// Retire one client under a shared deadline; a failed force is not permission
/// to launch a duplicate stdio process. Re-check through shutdown, which owns
/// the transport state transition and reports unconfirmed root termination.
async fn retire_rmcp_client(client: &RmcpClient) -> Result<(), StartupOutcomeError> {
    let start = TokioInstant::now();
    let graceful = tokio::time::timeout_at(start + MCP_SHUTDOWN_GRACE, client.shutdown());
    if matches!(graceful.await, Ok(Ok(()))) {
        return Ok(());
    }
    tokio::time::timeout_at(start + MCP_SHUTDOWN_TIMEOUT, async {
        client.force_shutdown().await;
        client.shutdown().await
    })
    .await
    .map_err(|_| StartupOutcomeError::Failed {
        error: "MCP client retirement timed out without confirmed termination".to_string(),
        is_timeout: true,
    })?
    .map_err(StartupOutcomeError::from)
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
async fn start_server_task(
    server_name: String,
    client: Arc<RmcpClient>,
    params: StartServerTaskParams,
) -> Result<ManagedClient, StartupOutcomeError> {
    let StartServerTaskParams {
        startup_deadline,
        startup_timeout,
        tool_timeout,
        tool_filter,
        tx_event,
        diagnostics,
        elicitation_requests,
        client_elicitation_capability,
        supports_openai_form_elicitation,
        tool_catalog_revision,
        discover_tools,
        catalog_refresh_cancel,
        deferred_registration,
    } = params;
    let deferred_revision = deferred_registration
        .as_ref()
        .map_or(0, |registration| registration.revision());
    let params = mcp_initialize_request_params(
        client_elicitation_capability,
        supports_openai_form_elicitation,
    );

    let send_elicitation = elicitation_requests.make_sender(server_name.clone(), tx_event.clone());
    let send_progress = make_progress_sender(tx_event, diagnostics);
    let (tool_list_changed_tx, tool_list_changed_rx) = async_channel::bounded(1);
    let tool_catalog_refresh = tool_list_changed_tx.clone();
    let tool_refresh_cancel = catalog_refresh_cancel.clone();
    let send_tool_list_changed: SendToolListChanged = Box::new(move || {
        if tool_refresh_cancel.is_cancelled() {
            return async {}.boxed();
        }
        let tool_list_changed_tx = tool_list_changed_tx.clone();
        async move {
            let _ = tool_list_changed_tx.try_send(());
        }
        .boxed()
    });

    let peer = client
        .initialize_with_notifications_until(
            params,
            startup_deadline,
            startup_timeout,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
        )
        .await
        .map_err(StartupOutcomeError::from)?;

    let mut next = negotiated_catalog(peer, discover_tools, Vec::new());
    // Drain earlier notifications; only changes during discovery need a refresh.
    let _ = tool_list_changed_rx.try_recv();
    if next.server_supports_tools_capability {
        let mut remaining = tool_timeout;
        let tools = list_tools_for_session_uncached(
            &server_name,
            "initial",
            &client,
            tool_timeout,
            &mut remaining,
            next.server_instructions.as_deref(),
        ).await.map_err(StartupOutcomeError::from)?;
        next.replace_tools(filter_tools(tools, &tool_filter));
    }
    if !next.server_supports_tools_capability {
        tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
    }
    let catalog = Arc::new(ArcSwap::from_pointee(next));

    let live_deferred_catalog = deferred_registration.map(|registration| {
        Arc::new(LiveDeferredCatalog {
            registration,
            cancel_token: catalog_refresh_cancel.clone(),
            client: Arc::downgrade(&client),
            catalog: Arc::clone(&catalog),
            refreshed_revision: AtomicU64::new(deferred_revision),
        })
    });
    {
        spawn_tool_catalog_refresh_worker(
            server_name.clone(),
            Arc::downgrade(&client),
            tool_timeout,
            tool_filter.clone(),
            Arc::clone(&catalog),
            tool_catalog_revision,
            catalog_refresh_cancel.clone(),
            tool_list_changed_rx,
            live_deferred_catalog.as_ref().map(Arc::downgrade),
        );
    }

    let managed = ManagedClient {
        client: Arc::clone(&client),
        catalog,
        tool_catalog_refresh,
        live_deferred_catalog,
        catalog_refresh_cancel,
        tool_timeout,
        tool_filter,
    };


    Ok(managed)
}

fn mcp_initialize_request_params(
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
) -> InitializeRequestParams {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = Some(client_elicitation_capability);
    if supports_openai_form_elicitation {
        capabilities.extensions = Some(BTreeMap::from([(
            OPENAI_FORM_CAPABILITY.to_string(),
            JsonObject::new(),
        )]));
    }
    InitializeRequestParams::new(
        capabilities,
        Implementation::new("codex-mcp-client", env!("CARGO_PKG_VERSION")).with_title("Codex"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_06_18)
}

struct StartServerTaskParams {
    startup_deadline: TokioInstant,
    startup_timeout: Duration,
    tool_timeout: Duration,
    tool_filter: ToolFilter,
    tx_event: Sender<Event>,
    diagnostics: Option<McpDiagnostics>,
    elicitation_requests: ElicitationRequestManager,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    tool_catalog_revision: Arc<AtomicU64>,
    discover_tools: bool,
    catalog_refresh_cancel: CancellationToken,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
async fn make_rmcp_client(
    server_name: &str,
    config: McpServerConfig,
    runtime_context: McpRuntimeContext,
    startup_deadline: TokioInstant,
) -> Result<RmcpClient, StartupOutcomeError> {
    RmcpClient::new_stdio_client(
        runtime_context.local_stdio_environment(),
        runtime_context.local_fallback_cwd(),
        config.command,
        config.args,
        config.env,
        &config.env_vars,
        config.cwd,
        startup_deadline,
    )
    .await
    .map_err(StartupOutcomeError::from)
}
