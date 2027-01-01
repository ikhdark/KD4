//! RMCP client lifecycle for MCP server connections.
//!
//! This module owns process startup and initialization. [`tool_catalog`] owns
//! discovery, schema validators and catalog refresh for each client.
//! Higher-level aggregation and resource/tool APIs live in
//! [`crate::connection_manager`].

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::connection_manager::DeferredCatalogKey;
use crate::connection_manager::DeferredCatalogState;
use crate::connection_manager::LiveDeferredCatalog;
use crate::connection_manager::McpDiagnostics;
use crate::elicitation::ElicitationRequestManager;
use crate::mcp::ToolPluginProvenance;
use crate::runtime::McpRuntimeContext;
use crate::tools::ToolFilter;
use anyhow::Result;
use codex_async_utils::CurrentValue;
use async_channel::Sender;
use codex_async_utils::OrCancelExt;
use codex_config::McpServerConfig;
use codex_protocol::protocol::Event;
use codex_rmcp_client::RmcpClient;
use futures::future::BoxFuture;
use futures::future::Shared;
use rmcp::model::ElicitationCapability;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::instrument;
use tracing::warn;

mod catalog_refresh;
mod duration_metric;
mod startup;
mod tool_catalog;

pub(crate) use catalog_refresh::CatalogRefresh;
pub(crate) use catalog_refresh::CatalogUse;
pub use catalog_refresh::McpCatalogGap;
pub(crate) use tool_catalog::ManagedCatalogListing;
pub(crate) use tool_catalog::NegotiatedCatalog;
use tool_catalog::ToolDiscoveryTimeout;
pub use startup::DEFAULT_TOOL_TIMEOUT;
use duration_metric::ToolListDuration;
pub(crate) use startup::DEFAULT_STARTUP_TIMEOUT;
use startup::LateStart;
use startup::ManagedClientStartup;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// MCP server capability indicating that Codex should include [`SandboxState`]
/// in tool-call request `_meta` under this key.
pub const MCP_SANDBOX_STATE_META_CAPABILITY: &str = "codex/sandbox-state-meta";

pub(crate) const MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.duration_ms";

#[derive(Clone)]
pub(crate) struct ManagedClient {
    pub(crate) client: Arc<RmcpClient>,
    catalog: Arc<CurrentValue<Arc<NegotiatedCatalog>>>,
    tool_catalog_refresh: Arc<CatalogRefresh>,
    live_deferred_catalog: Option<Arc<LiveDeferredCatalog>>,
    catalog_refresh_cancel: CancellationToken,
    pub(crate) tool_filter: ToolFilter,
    pub(crate) tool_timeout: Duration,
}

impl ManagedClient {
    pub(crate) fn current_catalog(
        &self,
        purpose: CatalogUse,
    ) -> Result<Arc<NegotiatedCatalog>, McpCatalogGap> {
        if self.catalog_refresh_cancel.is_cancelled() {
            return Err(McpCatalogGap::Unavailable);
        }
        self.tool_catalog_refresh.observe(purpose, &self.catalog)
    }

    /// The same after a refresh that is under way. Only the check at the dispatch itself cannot wait.
    pub(crate) async fn settled_catalog(
        &self,
        purpose: CatalogUse,
    ) -> Result<Arc<NegotiatedCatalog>, McpCatalogGap> {
        self.tool_catalog_refresh
            .settled(purpose, purpose.limit().min(self.tool_timeout), &self.catalog_refresh_cancel)
            .await;
        let observed = self.current_catalog(purpose);
        if observed.is_err() && !self.client.is_healthy().await {
            return Err(McpCatalogGap::Unavailable);
        }
        observed
    }

    /// Initialize-time metadata remains valid while the tool list refreshes.
    pub(crate) fn negotiated_catalog(&self) -> Option<Arc<NegotiatedCatalog>> {
        (!self.catalog_refresh_cancel.is_cancelled()).then(|| self.catalog.load())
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

#[derive(Clone)]
pub(crate) struct AsyncManagedClient {
    pub(crate) approval_incarnation: u64,
    pub(crate) client: ManagedClientFuture,
    pub(crate) tool_filter: ToolFilter,
    tool_catalog_refresh: Arc<CatalogRefresh>,
    pub(crate) startup_complete: Arc<AtomicBool>,
    /// Only for a start that goes on after the limit of its server.
    late_start: Option<LateStart>,
    pub(crate) tool_plugin_provenance: Arc<ToolPluginProvenance>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) manager_owners: Arc<AtomicUsize>,
    pub(crate) manager_lease: Arc<std::sync::Mutex<Option<bool>>>,
    /// Catalog of an identical server already started in this process. A
    /// deferred client advertises it and starts only for an actual operation.
    deferred_catalog: Option<Arc<crate::connection_manager::BorrowedDeferredCatalog>>,
    deferred_revoked: Arc<AtomicBool>,
    deferred_refreshing: Arc<AtomicBool>,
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
        self.startup_driver.get().is_none()
            && !matches!(self.deferred_state(), DeferredCatalogState::Retired)
    }

    fn deferred_state(&self) -> DeferredCatalogState<'_> {
        let Some(borrowed) = self.deferred_catalog.as_ref() else {
            return DeferredCatalogState::Retired;
        };
        if self.cancel_token.is_cancelled()
            || self.startup_complete.load(Ordering::Acquire)
            || self.deferred_revoked.load(Ordering::Acquire)
        {
            return DeferredCatalogState::Retired;
        }
        let state = borrowed.state();
        let refreshing = match state {
            DeferredCatalogState::Current(_) => false,
            DeferredCatalogState::Refreshing(_) => true,
            DeferredCatalogState::Retired => {
                self.revoke_deferred_snapshot();
                return state;
            }
        };
        // Aggregates are cached by revision, so they must see both transitions.
        if self.deferred_refreshing.swap(refreshing, Ordering::AcqRel) != refreshing {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        state
    }

    pub(crate) async fn observed_deferred_state(&self) -> DeferredCatalogState<'_> {
        // Only inspect the already-running donor. Do not start a valid deferred client.
        if let Some(donor) = self.deferred_catalog.as_ref()
            && !matches!(self.deferred_state(), DeferredCatalogState::Retired)
            && !donor.donor_is_healthy().await
        {
            self.revoke_deferred_snapshot();
        }
        self.deferred_state()
    }

    /// The same after a refresh of the donor that is under way.
    pub(crate) async fn settled_deferred_state(&self, purpose: CatalogUse) -> DeferredCatalogState<'_> {
        if let Some(donor) = self.deferred_catalog.as_ref()
            && matches!(self.deferred_state(), DeferredCatalogState::Refreshing(_))
        {
            donor.settle(purpose).await;
        }
        self.observed_deferred_state().await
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
        deferred_key: Option<DeferredCatalogKey>,
        outlives_limit: bool,
    ) -> Self {
        let late_start = outlives_limit.then(|| LateStart::new(&server));
        let tool_filter = ToolFilter::from_config(&server);
        let startup_complete = Arc::new(AtomicBool::new(false));
        let (tool_catalog_refresh, notifications) = CatalogRefresh::new(Arc::clone(&tool_catalog_revision));
        let client = ManagedClientStartup {
            server_name,
            server,
            tx_event,
            diagnostics: startup_diagnostics,
            elicitation_requests,
            runtime_context,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_catalog_refresh: Arc::clone(&tool_catalog_refresh),
            notifications,
            cancel_token: cancel_token.clone(),
            provenance: Arc::clone(&tool_plugin_provenance),
            deferred_key,
            startup_complete: Arc::clone(&startup_complete),
            late_start: late_start.clone(),
            discover_tools,
        }.start();

        Self {
            client,
            approval_incarnation: Self::next_approval_incarnation(),
            tool_filter,
            startup_complete,
            late_start,
            tool_catalog_refresh,
            tool_plugin_provenance,
            cancel_token,
            manager_owners: Arc::new(AtomicUsize::new(1)),
            manager_lease: Arc::new(std::sync::Mutex::new(None)),
            deferred_catalog: None,
            deferred_revoked: Arc::new(AtomicBool::new(false)),
            deferred_refreshing: Arc::new(AtomicBool::new(false)),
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

    pub(crate) async fn client(&self) -> Result<ManagedClient, StartupOutcomeError> {
        self.drive_startup();
        self.client.clone().await
    }

    /// The same, but it does not wait for a start that outlives the limit of its server.
    pub(crate) async fn client_within_limit(&self) -> Result<ManagedClient, StartupOutcomeError> {
        let Some(late_start) = &self.late_start else {
            return self.client().await;
        };
        tokio::select! {
            biased;
            client = self.client() => client,
            limit = late_start.passed() => Err(StartupOutcomeError::StillStarting { limit }),
        }
    }

    /// The server ended, fell silent or did not start. Never drives a startup.
    pub(crate) async fn is_lost(&self) -> bool {
        self.cancel_token.is_cancelled()
            || match self.client.peek() {
                Some(Ok(managed)) => managed.client.is_lost().await,
                // The same configuration fails again.
                None | Some(Err(StartupOutcomeError::InvalidConfiguration { .. })) => false,
                Some(Err(_)) => true,
            }
    }

    /// Started, and no request waits for an answer.
    pub(crate) fn is_idle(&self) -> bool {
        matches!(self.client.peek(), Some(Ok(managed)) if managed.client.is_idle())
    }

    /// Whether the start succeeded, if it has ended.
    pub(crate) fn has_started(&self) -> bool {
        matches!(self.client.peek(), Some(Ok(_)))
    }

    /// Started, and with its tools as they are now if they arrive within the limit.
    pub(crate) async fn ready(&self, limit: Duration) -> Result<ManagedClient, StartupOutcomeError> {
        let client = self.client_within_limit().await?;
        self.tool_catalog_refresh.settled(CatalogUse::Listing, limit, &self.cancel_token).await;
        Ok(client)
    }

    pub(crate) fn invalidate_tool_catalog(&self) {
        self.tool_catalog_refresh.invalidate();
        self.revoke_deferred_snapshot();
    }

    pub(crate) async fn client_for_operation(&self) -> Result<ManagedClient, StartupOutcomeError> {
        if self.cancel_token.is_cancelled() {
            return Err(StartupOutcomeError::Cancelled);
        }
        let client = self.client_within_limit().or_cancel(&self.cancel_token).await;
        if self.cancel_token.is_cancelled() {
            return Err(StartupOutcomeError::Cancelled);
        }
        client.map_err(|_| StartupOutcomeError::Cancelled)?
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

    /// Invalidate snapshots when a transport or its startup is cancelled or closed.
    /// Reading the settled outcome must not drive optional or deferred startup.
    pub(crate) async fn observe_catalog_unavailable(&self) {
        if self.catalog_transport_closed.get().is_none()
            && (self.cancel_token.is_cancelled()
                || (if let Some(Ok(managed)) = self.client.peek() {
                    !managed.client.is_healthy().await
                } else {
                    false
                }))
        {
            self.catalog_transport_closed.get_or_init(|| {
                self.revision.fetch_add(1, Ordering::AcqRel);
            });
        }
    }
}

pub(crate) const STARTUP_FAILED: &str = "MCP startup failed";
const SERVER_OUTPUT: &str = "Last stderr output of the server:";

#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum StartupOutcomeError {
    #[error("MCP startup cancelled")]
    Cancelled,
    #[error("{}: {error}", STARTUP_FAILED)]
    InvalidConfiguration { error: String },
    // We can't store the original error here because anyhow::Error doesn't implement
    // `Clone`.
    #[error("{}: {error}", STARTUP_FAILED)]
    Failed {
        error: String,
        is_timeout: bool,
        /// Only for the user: it can hold anything that the server prints.
        server_output: Option<String>,
    },
    #[error("the server has not started within {limit:?}. Its start goes on, and its tools are added when it is ready")]
    StillStarting { limit: Duration },
}

impl StartupOutcomeError {
    /// Say what the server itself printed: the transport only knows that it stopped or kept silent.
    fn with_server_output(self, stderr: Option<String>) -> Self {
        match self {
            Self::Failed { error, is_timeout, .. } => {
                Self::Failed { error, is_timeout, server_output: stderr }
            }
            error => error,
        }
    }

    /// The reason, as the user reads it.
    pub(crate) fn for_user(&self) -> String {
        match self {
            Self::Failed { error, server_output: Some(stderr), .. } => {
                format!("{error}\n{SERVER_OUTPUT}\n{stderr}")
            }
            Self::Failed { error, .. } | Self::InvalidConfiguration { error } => error.clone(),
            Self::Cancelled | Self::StillStarting { .. } => self.to_string(),
        }
    }

    pub(crate) fn is_timeout(&self) -> bool {
        match self {
            Self::Cancelled | Self::InvalidConfiguration { .. } => false,
            Self::StillStarting { .. } => true,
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
            server_output: None,
        }
    }
}

/// Model and hook names are derived safely from any text, and settings use the name as it is.
pub fn is_valid_mcp_server_name(server_name: &str) -> bool {
    !server_name.trim().is_empty() && !server_name.chars().any(char::is_control)
}

const MCP_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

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
        server_output: None,
    })?
    .map_err(StartupOutcomeError::from)
}
