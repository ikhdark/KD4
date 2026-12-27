//! Aggregates MCP server connections for Codex.
//!
//! [`McpConnectionManager`] owns the set of running async RMCP clients keyed by
//! MCP server name. Startup and diagnostics live in [`startup`], resource
//! collection in [`resources`] and tool dispatch in [`tool_calls`]. The manager
//! owns shared state, tool aggregation, approval policy and shutdown.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::elicitation::ElicitationRequestManager;
use crate::elicitation::ElicitationRequestRouter;
use crate::mcp::ToolPluginProvenance;
use crate::rmcp_client::AsyncManagedClient;
use crate::rmcp_client::ManagedCatalogListing;
use crate::rmcp_client::ManagedClient;
use crate::rmcp_client::StartupOutcomeError;
use crate::server::McpServerMetadata;
use crate::tools::ToolInfo;
use crate::tools::normalize_tools_for_model_with_prefix;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use codex_config::Constrained;
use codex_config::McpServerConfig;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_rmcp_client::ElicitationResponse;
use futures::FutureExt;
use rmcp::model::RequestId;
use tokio::task::JoinSet;
use tracing::Instrument;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

mod deferred_catalog;
mod resources;
mod startup;
mod tool_calls;

pub(crate) use deferred_catalog::BorrowedDeferredCatalog;
pub(crate) use deferred_catalog::DeferredCatalogRegistration;
pub(crate) use deferred_catalog::LiveDeferredCatalog;
pub use resources::McpServerCollection;
pub use resources::McpServerCollectionError;
use startup::ClientReuseContext;
pub use startup::McpDiagnosticFuture;
pub(crate) use startup::McpDiagnostics;
pub use startup::McpStartupOrigin;
pub(crate) use startup::record_mcp_diagnostic;
pub use startup::redacted_mcp_diagnostic;
pub use tool_calls::McpInputContractError;
pub use tool_calls::McpOutputContractError;
pub use tool_calls::mcp_tool_contract_matches;

const PLUGIN_SERVER_DISABLED: &str = "workspace policy disabled this plugin server";
const GRACEFUL_SHUTDOWN_FAILED: &str = "MCP client graceful shutdown failed";
const CATALOG_REFRESHING: &str = "MCP negotiated catalog is refreshing";

#[derive(Debug, thiserror::Error)]
pub enum McpServerAccessError {
    #[error("unknown MCP server '{0}'")]
    Unknown(String),
    #[error("MCP server '{0}' is disabled by configuration")]
    ConfigDisabled(String),
    #[error("workspace policy disabled plugin MCP server '{0}'")]
    WorkspaceDisabled(String),
    #[error("MCP client for server '{0}' is unavailable")]
    Unavailable(String),
    #[error("MCP server '{0}' did not advertise the resources capability")]
    ResourcesUnsupported(String),
}

/// A thin wrapper around a set of running [`codex_rmcp_client::RmcpClient`] instances.
pub struct McpConnectionManager {
    clients: HashMap<String, AsyncManagedClient>,
    server_definitions: HashMap<String, McpServerConfig>,
    server_metadata: HashMap<String, McpServerMetadata>,
    required_servers: Vec<String>,
    tool_plugin_provenance: Arc<ToolPluginProvenance>,
    tool_catalog_revision: Arc<AtomicU64>,
    tool_catalog_cache: StdMutex<Option<Arc<McpToolCatalogSnapshot>>>,
    prefix_mcp_tool_names: bool,
    elicitation_requests: ElicitationRequestManager,
    client_reuse_context: ClientReuseContext,
    shutdown_started: AtomicBool,
    shutdown_complete: tokio::sync::watch::Sender<bool>,
    startup_diagnostics_complete: tokio::sync::watch::Sender<bool>,
}

/// Tools and coverage observed in the same aggregate build.
pub struct McpToolCatalogSnapshot {
    /// None means bounded retries could not capture one catalog revision.
    pub revision: Option<u64>,
    pub tools: Arc<Vec<ToolInfo>>,
    pub resources_available: bool,
    pub pending_servers: Vec<String>,
    /// Servers whose discovery or model-facing projection did not complete.
    pub failed_servers: Vec<String>,
}

struct ShutdownCompletion(tokio::sync::watch::Sender<bool>);

impl Drop for ShutdownCompletion {
    fn drop(&mut self) {
        // Every terminal task outcome, including panic, releases all shutdown waiters.
        self.0.send_replace(true);
    }
}

async fn shutdown_clients_with_deadline<T, G, GFut, F, FFut>(
    clients: &[T],
    grace_period: Duration,
    graceful_shutdown: G,
    force_shutdown: F,
) where
    T: Clone + Send + 'static,
    G: Fn(T) -> GFut,
    GFut: Future<Output = Result<()>> + Send + 'static,
    F: Fn(T) -> FFut,
    FFut: Future<Output = ()> + Send + 'static,
{
    let mut shutdowns = JoinSet::new();
    let mut graceful_clients = HashMap::new();
    for client in clients {
        let abort_handle = shutdowns.spawn(graceful_shutdown(client.clone()));
        graceful_clients.insert(abort_handle.id(), client.clone());
    }

    let mut failed_clients = Vec::new();
    let graceful_timed_out = tokio::time::timeout(grace_period, async {
        while let Some(result) = shutdowns.join_next_with_id().await {
            match result {
                Ok((id, result)) => {
                    if let Some(client) = graceful_clients.remove(&id)
                        && let Err(error) = result
                    {
                        warn!("{GRACEFUL_SHUTDOWN_FAILED}: {error:#}");
                        failed_clients.push(client);
                    }
                }
                Err(error) => {
                    warn!("{GRACEFUL_SHUTDOWN_FAILED}: {error}");
                    if let Some(client) = graceful_clients.remove(&error.id()) {
                        failed_clients.push(client);
                    }
                }
            }
        }
    })
    .await
    .is_err();

    if graceful_timed_out {
        shutdowns.abort_all();
        failed_clients.extend(graceful_clients.into_values());
    }

    if !failed_clients.is_empty() {
        let mut forced = JoinSet::new();
        for client in failed_clients {
            forced.spawn(force_shutdown(client));
        }
        let forced_result = tokio::time::timeout(grace_period, async {
            while let Some(result) = forced.join_next().await {
                if let Err(error) = result {
                    warn!("MCP client forced shutdown failed: {error}");
                }
            }
        })
        .await;
        if forced_result.is_err() {
            warn!("MCP client forced shutdown exceeded its deadline");
            forced.abort_all();
        }
    }
}

impl McpConnectionManager {
    /// Availability of the same aggregate that supplies the tool inventory.
    pub async fn catalog_availability(&self) -> (Vec<String>, Vec<String>) {
        let snapshot = self.tool_catalog_snapshot().await;
        (snapshot.pending_servers.clone(), snapshot.failed_servers.clone())
    }

    fn admitted_clients(&self) -> impl Iterator<Item = (&String, &AsyncManagedClient)> {
        self.clients.iter().filter(|(name, _)| self.tool_plugin_provenance.admits(name))
    }

    pub fn has_servers(&self) -> bool {
        self.admitted_clients().next().is_some()
    }

    /// Invalidates resource contents even when a runtime update reuses live connections.
    /// Refreshes discovery through each connection's existing catalog owner,
    /// including connections retained by a runtime configuration refresh.
    pub fn invalidate_caches(&self) {
        for client in self.clients.values() {
            client.invalidate_tool_catalog();
        }
        self.tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
    }

    /// Monotonic identity for in-place changes to this manager's model-facing
    /// tool catalog. Replacing the manager is tracked by the owning runtime
    /// generation; this revision covers refreshes that reuse the manager.
    pub async fn tool_catalog_revision(&self) -> u64 {
        for (_, client) in self.admitted_clients() {
            // Revoke invalid donor snapshots before reusing an aggregate.
            client.observed_deferred_snapshot().await;
            client.observe_catalog_unavailable().await;
        }
        self.tool_catalog_revision.load(Ordering::Acquire)
            + self.tool_plugin_provenance.workspace_revision()
            // Pending servers are omitted from snapshots. Their first completed
            // startup must invalidate that snapshot even without a tools change
            // notification (including servers exposing only resources).
            + self
                .clients
                .values()
                .filter(|client| client.startup_complete.load(Ordering::Acquire))
                .count() as u64
    }

    pub fn shutdown_started(&self) -> bool {
        self.shutdown_started.load(Ordering::Acquire)
    }

    /// Stop all MCP clients with one manager-wide grace period before forcing process trees.
    pub async fn shutdown(&self) {
        let mut completion = self.shutdown_complete.subscribe();
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            let _ = completion.wait_for(|finished| *finished).await;
            return;
        }
        let clients = self.clients.values().cloned().collect::<Vec<_>>();
        let completion = ShutdownCompletion(self.shutdown_complete.clone());
        let mut startup_diagnostics = self.startup_diagnostics_complete.subscribe();
        // Keep cleanup alive if an interrupt cancels the refresh that requested it.
        let shutdown_task = tokio::spawn(async move {
            let _completion = completion;
            shutdown_clients_with_deadline(
                &clients,
                Duration::from_secs(2),
                |client| async move { client.shutdown().await },
                |client| async move { client.force_shutdown().await },
            )
            .await;
            let _ = startup_diagnostics.wait_for(|recorded| *recorded).await;
        });
        if let Err(error) = shutdown_task.await {
            warn!("MCP client shutdown task failed: {error}");
        }
    }

    /// Whether the owned shutdown task has reached a terminal outcome.
    pub fn shutdown_finished(&self) -> bool {
        *self.shutdown_complete.borrow()
    }

    /// Private authority inputs for approval hashing. Never surface or log
    /// configured environment values. Each stdio process is incarnation-scoped.
    pub fn approval_authority(&self, server: &str) -> Option<serde_json::Value> {
        let config = self.server_definitions.get(server)?;
        let client = self.clients.get(server)?;
        Some(serde_json::json!({
            "command": config.command,
            "args": config.args,
            "env": config.env,
            "env_vars": config.env_vars,
            "cwd": config.cwd,
            // Keep the host-local approval authority stable across config upgrades.
            "environment": codex_exec_server::LOCAL_ENVIRONMENT_ID,
            "connection": client.approval_incarnation,
        }))
    }

    pub fn plugin_id_for_mcp_server_name(&self, server_name: &str) -> Option<&str> {
        self.tool_plugin_provenance
            .plugin_id_for_mcp_server_name(server_name)
    }

    pub fn is_selected_plugin_mcp_server(&self, server_name: &str) -> bool {
        self.tool_plugin_provenance
            .is_selected_plugin_mcp_server(server_name)
    }

    pub fn tool_approval_mode(
        &self,
        server_name: &str,
        tool_name: &str,
    ) -> codex_config::AppToolApproval {
        self.server_metadata
            .get(server_name)
            .map(|metadata| metadata.tool_approval_mode(tool_name))
            .unwrap_or_default()
    }

    pub fn set_approval_policy(&self, approval_policy: &Constrained<AskForApproval>) {
        if let Ok(mut policy) = self.elicitation_requests.approval_policy.lock() {
            *policy = approval_policy.value();
        }
    }

    pub fn set_permission_profile(&self, permission_profile: PermissionProfile) {
        if let Ok(mut profile) = self.elicitation_requests.permission_profile.lock() {
            *profile = permission_profile;
        }
    }

    pub fn elicitations_auto_deny(&self) -> bool {
        self.elicitation_requests.auto_deny()
    }

    pub fn set_elicitations_auto_deny(&self, auto_deny: bool) {
        self.elicitation_requests.set_auto_deny(auto_deny);
    }

    pub fn elicitation_router(&self) -> ElicitationRequestRouter {
        self.elicitation_requests.router()
    }

    pub async fn resolve_elicitation(
        &self,
        server_name: String,
        id: RequestId,
        response: ElicitationResponse,
    ) -> Result<()> {
        self.elicitation_requests
            .resolve(server_name, id, response)
            .await
    }

    pub(crate) async fn wait_for_status_tool_catalog(
        &self,
        server_name: &str,
    ) -> Result<(), McpServerCollectionError> {
        let diagnostic = |message| McpServerCollectionError::new(server_name.to_owned(), message);
        let client = self
            .client_registration(server_name)
            .map_err(|error| McpServerCollectionError::new(server_name.to_owned(), error))?;
        let config = self.server_definitions.get(server_name);
        let startup = config.and_then(|config| config.startup_timeout_sec)
            .unwrap_or(crate::rmcp_client::DEFAULT_STARTUP_TIMEOUT);
        let discovery = config.and_then(|config| config.tool_timeout_sec)
            .unwrap_or(crate::rmcp_client::DEFAULT_TOOL_TIMEOUT);
        let readiness = async {
            let client = client.client().await.map_err(|err| diagnostic(match err {
                StartupOutcomeError::Cancelled => "MCP tool startup was cancelled",
                StartupOutcomeError::InvalidConfiguration { .. } => "MCP tool startup rejected invalid configuration",
                err if err.is_timeout() => "MCP initialization or tool discovery timed out",
                _ => "MCP initialization or tool discovery failed",
            }))?;
            if !client.client.is_healthy().await || client.current_catalog().is_none() {
                return Err(diagnostic("MCP tool catalog is unavailable after startup"));
            }
            Ok(())
        };
        tokio::time::timeout(startup.saturating_add(discovery), readiness)
            .await
            .map_err(|_| diagnostic("MCP tool catalog is pending after the status deadline"))?
    }

    pub async fn wait_for_server_ready(&self, server_name: &str, timeout: Duration) -> bool {
        if !self.tool_plugin_provenance.admits(server_name) { return false; }
        let Some(async_managed_client) = self.clients.get(server_name) else {
            return false;
        };

        let readiness = async {
            let Ok(client) = async_managed_client.client_for_operation().await else {
                return false;
            };
            client.client.is_healthy().await && client.current_catalog().is_some()
                && self.tool_plugin_provenance.admits(server_name)
        };
        // Connector discovery also uses this as a non-waiting probe. A ready
        // client is not enough if its live health check is still pending.
        if timeout.is_zero() {
            return readiness.now_or_never().unwrap_or(false);
        }
        let deadline = tokio::time::sleep(timeout).deadline();
        matches!(tokio::time::timeout_at(deadline, readiness).await, Ok(true))
            && tokio::time::Instant::now() < deadline
    }

    /// Returns an immutable tool view, with coverage observed during the same build.
    #[instrument(level = "trace", skip_all, fields(mcp_server_count = self.clients.len()))]
    pub async fn tool_catalog_snapshot(&self) -> Arc<McpToolCatalogSnapshot> {
        // Retry one raced build, but never wait indefinitely for a quiet interval.
        let mut retry = true;
        loop {
            let revision = self.tool_catalog_revision().await;
            if let Some(snapshot) = self.cached_tool_catalog(revision) {
                return snapshot;
            }

            let (mut snapshot, task_failed) = self.build_tool_catalog().await;
            if revision != self.tool_catalog_revision().await {
                if retry {
                    retry = false;
                    tokio::task::yield_now().await;
                    continue;
                }
                // The aggregate spans revisions. Do not give it a clean revision or cache it.
                return Arc::new(snapshot);
            }

            snapshot.revision = Some(revision);
            let snapshot = Arc::new(snapshot);
            // A failed listing task does not invalidate the other servers'
            // results, but the next observer should try to fill the gap.
            if !task_failed {
                *self
                    .tool_catalog_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&snapshot));
            }
            return snapshot;
        }
    }

    pub async fn list_all_tools_snapshot(&self) -> Arc<Vec<ToolInfo>> {
        Arc::clone(&self.tool_catalog_snapshot().await.tools)
    }

    fn cached_tool_catalog(&self, revision: u64) -> Option<Arc<McpToolCatalogSnapshot>> {
        self.tool_catalog_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|cached| cached.revision == Some(revision))
            .cloned()
    }

    async fn build_tool_catalog(&self) -> (McpToolCatalogSnapshot, bool) {
        let mut tools = Vec::new();
        let mut resources_available = false;
        let mut pending_servers = Vec::new();
        let mut failed_servers = Vec::new();
        let mut available_server_count = 0;
        let mut task_failed = false;
        let mut listings = JoinSet::new();
        let mut names_by_task = HashMap::new();
        for (name, config) in &self.server_definitions {
            if !config.enabled || !self.tool_plugin_provenance.admits(name) {
                continue;
            }
            let Some(client) = self.clients.get(name).cloned() else {
                failed_servers.push(name.clone());
                continue;
            };
            let span = trace_span!("list_tools_for_server", server_name = %name);
            let task = listings.spawn(async move { client.observe_catalog_listing().await }.instrument(span));
            names_by_task.insert(task.id(), name);
        }
        while let Some(result) = listings.join_next_with_id().await {
            let (id, observation) = match result {
                Ok((id, observation)) => (id, observation),
                Err(error) => {
                    task_failed = true;
                    let name = names_by_task[&error.id()];
                    warn!(server_name = %name, "MCP server tool listing task failed");
                    (error.id(), ManagedCatalogListing::Unavailable)
                }
            };
            let name = names_by_task.remove(&id).expect("all listing tasks have a server");
            match observation {
                ManagedCatalogListing::Pending => pending_servers.push(name.clone()),
                ManagedCatalogListing::Unavailable => failed_servers.push(name.clone()),
                ManagedCatalogListing::Ready { tools: server_tools, supports_resources } => {
                    available_server_count += 1;
                    resources_available |= supports_resources;
                    tools.extend(server_tools.into_iter().map(|tool| self.with_server_metadata(tool)));
                }
            }
        }
        let (tools, partial_servers) =
            normalize_tools_for_model_with_prefix(tools, self.prefix_mcp_tool_names);
        let unavailable_server_count = pending_servers.len() + failed_servers.len();
        let incomplete_server_count = partial_servers.len();
        failed_servers.extend(partial_servers);
        pending_servers.sort_unstable();
        failed_servers.sort_unstable();
        failed_servers.dedup();
        trace!(
            available_server_count,
            unavailable_server_count,
            incomplete_server_count,
            tool_count = tools.len(),
            "built MCP tool list"
        );
        (
            McpToolCatalogSnapshot {
                revision: None,
                tools: Arc::new(tools),
                resources_available,
                pending_servers,
                failed_servers,
            },
            task_failed,
        )
    }

    /// Returns the current information for one raw tool name without rebuilding
    /// the aggregate catalog for every configured server.
    pub async fn tool_info(&self, server_name: &str, tool_name: &str) -> Option<ToolInfo> {
        if !self.tool_plugin_provenance.admits(server_name) { return None; }
        let managed_client = self.clients.get(server_name)?;
        managed_client
            .tool_info(tool_name)
            .await
            .map(|tool| self.with_server_metadata(tool))
    }

    pub async fn server_supports_sandbox_state_meta_capability(
        &self,
        server: &str,
    ) -> Result<bool> {
        Ok(self
            .client_by_name(server)
            .await?
            .current_catalog()
            .ok_or_else(|| anyhow!(CATALOG_REFRESHING))?
            .server_supports_sandbox_state_meta_capability)
    }

    /// Read identity and capabilities from the same initialized catalog.
    pub(crate) async fn list_available_server_metadata(
        &self,
    ) -> (HashMap<String, McpServerInfo>, HashMap<String, serde_json::Value>) {
        let mut server_infos = HashMap::new();
        let mut server_capabilities = HashMap::new();
        for (server_name, client) in self.admitted_clients() {
            if !client.startup_complete.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(managed_client) = client.client().await
                && let Some(catalog) = managed_client.current_catalog()
            {
                server_infos.insert(server_name.clone(), catalog.server_info.as_ref().clone());
                match serde_json::to_value(catalog.server_capabilities.as_ref()) {
                    Ok(capabilities) => {
                        server_capabilities.insert(server_name.clone(), capabilities);
                    }
                    Err(err) => warn!(server = %server_name, %err, "Failed to serialize MCP capabilities"),
                }
            }
        }
        (server_infos, server_capabilities)
    }

    fn with_server_metadata(&self, mut tool: ToolInfo) -> ToolInfo {
        let Some(metadata) = self.server_metadata.get(&tool.server_name) else {
            tool.supports_parallel_tool_calls = false;
            return tool;
        };

        tool.supports_parallel_tool_calls = metadata.supports_parallel_tool_calls;
        tool.omit_tools_from.clone_from(&metadata.omit_tools_from);
        tool
    }

    pub(crate) fn ensure_server_admitted(&self, name: &str) -> Result<()> {
        if !self.tool_plugin_provenance.admits(name) {
            return Err(McpServerAccessError::WorkspaceDisabled(name.to_owned()).into());
        }
        Ok(())
    }

    fn client_registration(&self, name: &str) -> Result<&AsyncManagedClient> {
        self.ensure_server_admitted(name)?;
        let config = self
            .server_definitions
            .get(name)
            .ok_or_else(|| McpServerAccessError::Unknown(name.to_owned()))?;
        if !config.enabled {
            return Err(McpServerAccessError::ConfigDisabled(name.to_owned()).into());
        }
        self.clients
            .get(name)
            .ok_or_else(|| McpServerAccessError::Unavailable(name.to_owned()).into())
    }

    async fn client_by_name(&self, name: &str) -> Result<ManagedClient> {
        let client = self.client_registration(name)?;
        let managed = client
            .client_for_operation()
            .await
            .with_context(|| McpServerAccessError::Unavailable(name.to_owned()))?;
        self.ensure_server_admitted(name)?;
        Ok(managed)
    }

}

impl Drop for McpConnectionManager {
    fn drop(&mut self) {
        if !self.shutdown_started.load(Ordering::Acquire) {
            for client in self.clients.values() {
                client.release_manager_without_shutdown();
            }
        }
        self.clients.clear();
    }
}
