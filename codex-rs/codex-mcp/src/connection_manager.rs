//! Aggregates MCP server connections for Codex.
//!
//! [`McpConnectionManager`] owns the set of running async RMCP clients keyed by
//! MCP server name. It coordinates startup status events, keeps server
//! metadata, aggregates tools/resources/templates across servers, routes tool
//! calls to the right client, and exposes the public manager API used by
//! `codex-core`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use crate::elicitation::ElicitationRequestManager;
use crate::elicitation::ElicitationRequestRouter;
use crate::mcp::ToolPluginProvenance;
use crate::rmcp_client::AsyncManagedClient;
use crate::rmcp_client::ManagedClient;
use crate::rmcp_client::NegotiatedCatalog;
use crate::rmcp_client::StartupOutcomeError;
use crate::runtime::McpRuntimeContext;
use crate::server::McpServerMetadata;
use crate::tools::ToolInfo;
use crate::tools::normalize_tools_for_model_with_prefix;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use arc_swap::ArcSwap;
use async_channel::Sender;
use codex_config::Constrained;
use codex_config::McpServerConfig;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupCompleteEvent;
use codex_protocol::protocol::McpStartupFailure;
use codex_protocol::protocol::McpStartupStatus;
use codex_protocol::protocol::McpStartupUpdateEvent;
use codex_protocol::protocol::new_mcp_startup_attempt_id;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::ToolCallObservation;
use futures::FutureExt;
use rmcp::model::ElicitationCapability;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestId;
use serde_json::Value as JsonValue;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::info_span;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

/// Configuration identity for optional local stdio deferral. An explicit cwd
/// is already in the transport config; only a missing cwd uses the fallback.
#[derive(PartialEq)]
struct DeferredCatalogKey {
    server_name: String,
    config: McpServerConfig,
    fallback_cwd: Option<PathBuf>,
    elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
}

pub(crate) struct DeferredCatalogRegistration {
    key: DeferredCatalogKey,
    invalidation: AtomicU64,
}

impl DeferredCatalogRegistration {
    pub(crate) fn invalidate(&self) {
        self.invalidation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn revision(&self) -> u64 {
        self.invalidation.load(Ordering::Acquire)
    }
}

/// A registry entry indexes the live negotiated catalog; it never owns a
/// transport, a catalog payload, or even the config key after the owner exits.
pub(crate) struct LiveDeferredCatalog {
    pub(crate) registration: Arc<DeferredCatalogRegistration>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) client: Weak<RmcpClient>,
    pub(crate) catalog: Arc<ArcSwap<NegotiatedCatalog>>,
    pub(crate) refreshed_revision: AtomicU64,
}

impl LiveDeferredCatalog {
    fn snapshot(&self) -> Option<Arc<NegotiatedCatalog>> {
        let revision = self.registration.revision();
        if self.cancel_token.is_cancelled()
            || self.refreshed_revision.load(Ordering::Acquire) != revision
        {
            return None;
        }
        let _client = self.client.upgrade()?;
        let catalog = self.catalog.load_full();
        (self.registration.revision() == revision && !self.cancel_token.is_cancelled())
            .then_some(catalog)
    }

    pub(crate) fn register(self: &Arc<Self>) {
        let mut catalogs = deferred_catalogs();
        if self.cancel_token.is_cancelled() {
            return;
        }
        catalogs.retain(|entry| {
            entry.upgrade().is_some_and(|entry| {
                !entry.cancel_token.is_cancelled() && entry.registration.key != self.registration.key
            })
        });
        if catalogs.len() == MAX_DEFERRED_CATALOG_ENTRIES {
            catalogs.pop_front();
        }
        catalogs.push_back(Arc::downgrade(self));
    }
}

const MAX_DEFERRED_CATALOG_ENTRIES: usize = 128;
static DEFERRED_CATALOGS: std::sync::LazyLock<StdMutex<VecDeque<Weak<LiveDeferredCatalog>>>> =
    std::sync::LazyLock::new(Default::default);

fn deferred_catalogs() -> std::sync::MutexGuard<'static, VecDeque<Weak<LiveDeferredCatalog>>> {
    DEFERRED_CATALOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) struct BorrowedDeferredCatalog {
    snapshot: Arc<NegotiatedCatalog>,
    donor: Weak<LiveDeferredCatalog>,
}

impl BorrowedDeferredCatalog {
    pub(crate) fn current(&self) -> Option<&NegotiatedCatalog> {
        let current = self.donor.upgrade()?.snapshot()?;
        Arc::ptr_eq(&self.snapshot, &current).then_some(self.snapshot.as_ref())
    }
}

fn find_deferred_catalog(key: &DeferredCatalogKey) -> Option<Arc<BorrowedDeferredCatalog>> {
    let entry = {
        let mut catalogs = deferred_catalogs();
        let mut matched = None;
        catalogs.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            if entry.cancel_token.is_cancelled() {
                return false;
            }
            if &entry.registration.key == key {
                matched = Some(entry);
            }
            true
        });
        matched
    }?;
    Some(Arc::new(BorrowedDeferredCatalog {
        snapshot: entry.snapshot()?,
        donor: Arc::downgrade(&entry),
    }))
}

fn deferred_catalog_key(
    server_name: &str,
    server: &McpServerConfig,
    runtime_context: &McpRuntimeContext,
    elicitation_capability: &ElicitationCapability,
    supports_openai_form_elicitation: bool,
) -> Option<DeferredCatalogKey> {
        let config = server;
    runtime_context.local_stdio_environment()?;
    Some(DeferredCatalogKey {
        server_name: server_name.to_owned(),
        config: config.clone(),
        fallback_cwd: config.cwd.is_none().then(|| runtime_context.local_fallback_cwd()),
        elicitation_capability: elicitation_capability.clone(),
        supports_openai_form_elicitation,
    })
}

const MCP_UI_META_KEY: &str = "ui";
const MCP_UI_VISIBILITY_META_KEY: &str = "visibility";
const MCP_UI_MODEL_VISIBILITY: &str = "model";
const MAX_MCP_SERVER_COLLECTION_ERROR_CHARS: usize = 240;
const MAX_MCP_COLLECTION_PAGES: usize = 100;
const MAX_MCP_COLLECTION_ITEMS: usize = 10_000;

/// Arguments did not match the selected MCP tool's wire contract.
#[derive(Debug, thiserror::Error)]
#[error("MCP tool `{server}/{tool}` requires object arguments matching its advertised input schema; no call was sent")]
pub struct McpInputContractError {
    server: String,
    tool: String,
}

/// The server completed a call but did not fulfill its advertised output
/// contract. The retained response is evidence of the call, not validated data.
#[derive(thiserror::Error)]
#[error("MCP tool `{server}/{tool}` returned missing or invalid structured content for its advertised output schema; the call was sent. Check its effects before retrying")]
pub struct McpOutputContractError {
    server: String,
    tool: String,
    unvalidated_response: CallToolResult,
}

impl McpOutputContractError {
    pub fn into_unvalidated_response(self) -> CallToolResult {
        self.unvalidated_response
    }
}

impl std::fmt::Debug for McpOutputContractError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Do not emit server payloads into diagnostic logs.
        std::fmt::Display::fmt(self, formatter)
    }
}

// An exhaustive collection returns a retained prefix with its retry cursor on
// late failure. Metadata travels with the page so single-server callers cannot
// accidentally drop the incomplete status when extracting a successful prefix.
async fn collect_resource_pages<T, F, Fut>(
    budget: Duration,
    stop_after_page: impl Fn(&[T]) -> bool,
    mut fetch: F,
) -> Result<(Vec<T>, Option<String>, Option<rmcp::model::MetaObject>)>
where
    F: FnMut(Option<String>, Duration) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    let deadline = tokio::time::Instant::now() + budget;
    let mut items = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut completed_pages = 0;
    let failure = loop {
        if completed_pages == MAX_MCP_COLLECTION_PAGES {
            break "collection page limit reached".to_string();
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break "collection deadline expired".to_string();
        }
        let page = tokio::time::timeout_at(deadline, fetch(cursor.clone(), remaining)).await;
        let (page_items, next) = match page {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => break sanitize_server_collection_error(error),
            Err(_) => break "collection deadline expired".to_string(),
        };
        if items.len().saturating_add(page_items.len()) > MAX_MCP_COLLECTION_ITEMS {
            break "collection item limit reached; retry the unconsumed page".to_string();
        }
        let stop = stop_after_page(&page_items);
        items.extend(page_items);
        completed_pages += 1;
        cursor = next;
        let Some(next) = cursor.as_ref() else {
            return Ok((items, None, None));
        };
        if !seen.insert(next.clone()) {
            break "server returned a repeated continuation cursor".to_string();
        }
        if stop {
            return Ok((items, cursor, None));
        }
    };
    if completed_pages == 0 {
        return Err(anyhow!(failure));
    }
    let message = format!("incomplete collection after {completed_pages} page(s): {failure}");
    let mut meta = rmcp::model::MetaObject::new();
    meta.insert("codex/collectionError".into(), JsonValue::String(message));
    Ok((items, cursor, Some(meta)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServerCollectionError {
    pub server: String,
    pub message: String,
}

impl McpServerCollectionError {
    pub(crate) fn new(server: String, message: impl Display) -> Self {
        Self {
            server,
            message: sanitize_server_collection_error(message),
        }
    }
}

#[derive(Debug)]
pub struct McpServerCollection<T> {
    pub results: HashMap<String, T>,
    pub errors: Vec<McpServerCollectionError>,
}

impl<T> Default for McpServerCollection<T> {
    fn default() -> Self {
        Self {
            results: HashMap::new(),
            errors: Vec::new(),
        }
    }
}

fn sanitize_server_collection_error(message: impl Display) -> String {
    use std::fmt::Write;

    const MAX: usize = MAX_MCP_SERVER_COLLECTION_ERROR_CHARS;
    const MARKER: &str = " … ";
    const HEAD: usize = (MAX - 3) / 2;
    const TAIL: usize = MAX - 3 - HEAD;

    #[derive(Default)]
    struct Summary {
        short: String,
        count: usize,
        tail: VecDeque<char>,
        space: bool,
    }

    impl Summary {
        fn push(&mut self, ch: char) {
            self.count = self.count.saturating_add(1);
            if self.count <= MAX {
                self.short.push(ch);
            }
            if self.tail.len() == TAIL {
                self.tail.pop_front();
            }
            self.tail.push_back(ch);
        }
    }

    impl Write for Summary {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for ch in text.chars() {
                if ch.is_whitespace() {
                    self.space = self.count > 0;
                } else {
                    if std::mem::take(&mut self.space) {
                        self.push(' ');
                    }
                    self.push(ch);
                }
            }
            Ok(())
        }
    }

    let mut summary = Summary::default();
    if write!(summary, "{message}").is_err() || summary.count == 0 {
        return "request failed".to_string();
    }
    if summary.count > MAX {
        let prefix_bytes = summary.short.char_indices().nth(HEAD).map(|(index, _)| index);
        summary.short.truncate(prefix_bytes.expect("summary holds the full prefix"));
        summary.short.push_str(MARKER);
        summary.short.extend(summary.tail);
    }
    summary.short
}

/// Returns whether a tool may be included in model-facing tool declarations.
///
/// Tools without visibility metadata remain visible.
/// Tools with visibility metadata are hidden unless they explicitly include `model`.
///
/// <https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx#resource-discovery>
pub fn tool_is_model_visible(tool: &ToolInfo) -> bool {
    let Some(visibility) = tool
        .tool
        .meta
        .as_deref()
        .and_then(|meta| meta.get(MCP_UI_META_KEY))
        .and_then(JsonValue::as_object)
        .and_then(|ui| ui.get(MCP_UI_VISIBILITY_META_KEY))
        .and_then(JsonValue::as_array)
    else {
        return true;
    };

    visibility
        .iter()
        .any(|target| target.as_str() == Some(MCP_UI_MODEL_VISIBILITY))
}

/// A thin wrapper around a set of running [`RmcpClient`] instances.
pub struct McpConnectionManager {
    clients: HashMap<String, AsyncManagedClient>,
    server_definitions: HashMap<String, McpServerConfig>,
    server_metadata: HashMap<String, McpServerMetadata>,
    required_servers: Vec<String>,
    tool_plugin_provenance: Arc<ToolPluginProvenance>,
    tool_catalog_revision: Arc<AtomicU64>,
    tool_catalog_cache: StdMutex<Option<CachedToolCatalog>>,
    prefix_mcp_tool_names: bool,
    elicitation_requests: ElicitationRequestManager,
    client_reuse_context: ClientReuseContext,
    shutdown_started: AtomicBool,
    shutdown_complete: tokio::sync::watch::Sender<bool>,
    startup_diagnostics_complete: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone)]
struct ClientReuseContext {
    runtime_context: McpRuntimeContext,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    discover_tools: bool,
}

impl ClientReuseContext {
    fn is_compatible_with(&self, other: &Self) -> bool {
        self.runtime_context
                .is_compatible_with(&other.runtime_context)
            && self.client_elicitation_capability == other.client_elicitation_capability
            && self.supports_openai_form_elicitation == other.supports_openai_form_elicitation
            && self.discover_tools == other.discover_tools
    }
}

struct CachedToolCatalog {
    revision: u64,
    tools: Arc<Vec<ToolInfo>>,
}

pub(crate) enum StatusCatalogRefreshError {
    Disconnected,
    Listing(McpServerCollectionError),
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
                        warn!("MCP client graceful shutdown failed: {error:#}");
                        failed_clients.push(client);
                    }
                }
                Err(error) => {
                    warn!("MCP client graceful shutdown failed: {error}");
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

// One initial terminal result drives both notifications. Keep the existing
// concise status message and raw summary diagnostic as two views of a failure.
enum StartupTerminalStatus {
    Ready,
    Failed {
        status_error: String,
        summary_error: String,
    },
    Cancelled,
}

impl StartupTerminalStatus {
    fn as_update(&self) -> McpStartupStatus {
        match self {
            Self::Ready => McpStartupStatus::Ready,
            Self::Failed { status_error, .. } => McpStartupStatus::Failed { error: status_error.clone() },
            Self::Cancelled => McpStartupStatus::Cancelled,
        }
    }
}

pub type McpDiagnosticFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub(crate) type McpDiagnostics =
    Arc<dyn Fn(Event, Option<String>, SystemTime) -> McpDiagnosticFuture + Send + Sync>;

/// Submission and optional queued-refresh attribution for one manager startup.
pub struct McpStartupOrigin {
    submit_id: String,
    refresh_id: Option<String>,
    diagnostics: Option<McpDiagnostics>,
}

impl McpStartupOrigin {
    pub fn new(submit_id: String, refresh_id: Option<String>) -> Self {
        Self {
            submit_id,
            refresh_id,
            diagnostics: None,
        }
    }

    /// Admit redacted startup and progress diagnostics before live channel
    /// delivery, without re-publishing their events. Reconnects supply the
    /// parent MCP startup attempt ID separately from the live event payload.
    /// All observations carry the producer's capture time.
    pub fn with_diagnostics(
        mut self,
        record: impl Fn(Event, Option<String>, SystemTime) -> McpDiagnosticFuture + Send + Sync + 'static,
    ) -> Self {
        self.diagnostics = Some(Arc::new(record));
        self
    }
}

impl From<String> for McpStartupOrigin {
    fn from(submit_id: String) -> Self {
        Self::new(submit_id, None)
    }
}

impl McpConnectionManager {
    async fn reusable_client(
        &self,
        server_name: &str,
        server: &McpServerConfig,
    ) -> Option<&AsyncManagedClient> {
        let previous_server = self.server_definitions.get(server_name)?;
        let client = self.clients.get(server_name)?;
        if previous_server == server && client.is_deferred_unstarted() {
            // Reuse the unstarted deferred owner; a health check would start it.
            return Some(client);
        }
        if previous_server != server
            || !client.startup_complete.load(Ordering::Acquire)
        {
            return None;
        }
        let ready = client.client().await.ok()?;
        if !ready.client.is_healthy().await {
            return None;
        }
        Some(client)
    }

    /// Availability for the same revision-checked ready/cached catalog. Never
    /// wait for optional startup just to describe what has not become ready.
    pub async fn catalog_availability(&self) -> (Vec<String>, Vec<String>) {
        let mut pending = Vec::new();
        let mut failed = Vec::new();
        for (name, client) in &self.clients {
            if client.is_deferred_unstarted() {
                // Its identical catalog is already advertised; nothing is pending.
                continue;
            }
            if !client.startup_complete.load(Ordering::Acquire) {
                pending.push(name.clone());
            } else {
                match client.client().await {
                    Ok(managed) if managed.client.is_healthy().await => {
                        if managed.current_catalog().is_none() {
                            pending.push(name.clone());
                        }
                    }
                    _ => failed.push(name.clone()),
                }
            }
        }
        pending.sort();
        failed.sort();
        (pending, failed)
    }

    /// Returns the coarse negotiated resources capability for fully started servers.
    pub async fn has_ready_server_with_resources(&self) -> bool {
        for client in self.clients.values() {
            if client.is_deferred_unstarted()
                && client
                    .deferred_snapshot()
                    .is_some_and(|catalog| catalog.server_supports_resources_capability)
            {
                return true;
            }
            if !client.startup_complete.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(managed_client) = client.client().await
                && managed_client.client.is_healthy().await
                && managed_client
                    .current_catalog()
                    .is_some_and(|catalog| catalog.server_supports_resources_capability)
            {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        mcp_servers: &HashMap<String, McpServerConfig>,
        approval_policy: &Constrained<AskForApproval>,
        startup_origin: impl Into<McpStartupOrigin>,
        tx_event: Sender<Event>,
        startup_cancellation_token: CancellationToken,
        initial_permission_profile: PermissionProfile,
        runtime_context: McpRuntimeContext,
        prefix_mcp_tool_names: bool,
        client_elicitation_capability: ElicitationCapability,
        supports_openai_form_elicitation: bool,
        tool_plugin_provenance: ToolPluginProvenance,
        elicitation_lifecycle: Option<crate::ElicitationLifecycle>,
        elicitation_router: ElicitationRequestRouter,
        previous_manager: Option<&McpConnectionManager>,
    ) -> Self {
        Self::new_with_tool_discovery(
            mcp_servers,
            approval_policy,
            startup_origin,
            tx_event,
            startup_cancellation_token,
            initial_permission_profile,
            runtime_context,
            prefix_mcp_tool_names,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_plugin_provenance,
            elicitation_lifecycle,
            elicitation_router,
            previous_manager,
            /*discover_tools*/ true,
            /*defer_optional_servers*/ true,
        )
        .await
    }

    /// Resource-only helpers negotiate the same process and elicitation
    /// lifecycle without depending on an unrelated tools catalog.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_with_tool_discovery(
        mcp_servers: &HashMap<String, McpServerConfig>,
        approval_policy: &Constrained<AskForApproval>,
        startup_origin: impl Into<McpStartupOrigin>,
        tx_event: Sender<Event>,
        startup_cancellation_token: CancellationToken,
        initial_permission_profile: PermissionProfile,
        runtime_context: McpRuntimeContext,
        prefix_mcp_tool_names: bool,
        client_elicitation_capability: ElicitationCapability,
        supports_openai_form_elicitation: bool,
        tool_plugin_provenance: ToolPluginProvenance,
        elicitation_lifecycle: Option<crate::ElicitationLifecycle>,
        elicitation_router: ElicitationRequestRouter,
        previous_manager: Option<&McpConnectionManager>,
        discover_tools: bool,
        defer_optional_servers: bool,
    ) -> Self {
        let mut required_servers = mcp_servers
            .iter()
            .filter(|(_, server)| server.enabled && server.required)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        required_servers.sort();
        let mut reused_server_names = Vec::new();
        let mut join_set = JoinSet::new();
        let tool_plugin_provenance = Arc::new(tool_plugin_provenance);
        let client_reuse_context = ClientReuseContext {
            runtime_context: runtime_context.clone(),
            client_elicitation_capability: client_elicitation_capability.clone(),
            supports_openai_form_elicitation,
            discover_tools,
        };
        let reusable_previous_manager = previous_manager.filter(|previous| {
            !previous.shutdown_started()
                && previous
                    .client_reuse_context
                    .is_compatible_with(&client_reuse_context)
                && previous.elicitation_requests.approval_policy.lock()
                    .is_ok_and(|policy| *policy == approval_policy.value())
                && previous.elicitation_requests.permission_profile.lock()
                    .is_ok_and(|profile| *profile == initial_permission_profile)
        });
        let elicitation_requests = if let Some(previous) = reusable_previous_manager {
            previous.elicitation_requests.for_startup(&elicitation_router)
        } else {
            ElicitationRequestManager::new(
                approval_policy.value(),
                initial_permission_profile,
                elicitation_lifecycle,
                elicitation_router,
            )
        };
        let tool_catalog_revision = if let Some(previous) = reusable_previous_manager {
            let revision = Arc::clone(&previous.tool_catalog_revision);
            revision.fetch_add(1, Ordering::AcqRel);
            revision
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let McpStartupOrigin {
            submit_id: startup_submit_id,
            refresh_id,
            diagnostics,
        } = startup_origin.into();
        let startup_attempt_id = new_mcp_startup_attempt_id();
        let explicit_refresh = refresh_id.is_some();
        let mut terminal_observations = Vec::new();
        let mcp_servers = mcp_servers.clone();
        let server_definitions = mcp_servers
            .iter()
            .filter(|(_, server)| server.enabled)
            .map(|(name, server)| (name.clone(), server.clone()))
            .collect();
        // Own each manager lease before any later constructor await. If construction
        // is cancelled, the ordinary manager Drop releases even partially adopted clients.
        let mut manager = Self {
            clients: HashMap::new(),
            server_definitions,
            server_metadata: HashMap::new(),
            required_servers,
            tool_plugin_provenance: Arc::clone(&tool_plugin_provenance),
            tool_catalog_revision: Arc::clone(&tool_catalog_revision),
            tool_catalog_cache: StdMutex::new(None),
            prefix_mcp_tool_names,
            elicitation_requests: elicitation_requests.clone(),
            client_reuse_context,
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: tokio::sync::watch::channel(false).0,
            startup_diagnostics_complete: tokio::sync::watch::channel(diagnostics.is_none()).0,
        };
        for (server_name, server) in mcp_servers.iter().filter(|(_, server)| server.enabled)
        {
            manager
                .server_metadata
                .insert(server_name.clone(), McpServerMetadata::from(server));
            let reusable_client = match reusable_previous_manager {
                Some(previous)
                    if previous.client_reuse_context.runtime_context.server_scope_matches(
                        &manager.client_reuse_context.runtime_context, server,
                    ) =>
                {
                    previous.reusable_client(server_name, server).await
                }
                Some(_) => None,
                None => None,
            };
            if let Some(mut client) = reusable_client.and_then(AsyncManagedClient::retain_for_manager) {
                client.tool_plugin_provenance = Arc::clone(&tool_plugin_provenance);
                manager.clients.insert(server_name.clone(), client);
                reused_server_names.push(server_name.clone());
                continue;
            }
            let cancel_token = startup_cancellation_token.child_token();
            // Ad hoc status clients are never catalog donors for a thread or
            // another peer, even when an eligible status transport stays idle.
            let deferred_key = (discover_tools && !server.required && defer_optional_servers)
                .then(|| deferred_catalog_key(
                    &server_name,
                    &server,
                    &runtime_context,
                    &client_elicitation_capability,
                    supports_openai_form_elicitation,
                ))
                .flatten();
            let deferred_catalog = deferred_key
                .as_ref()
                .filter(|_| runtime_context.defers_optional_stdio_startup())
                .and_then(find_deferred_catalog);
            let deferred_registration = deferred_key.map(|key| {
                Arc::new(DeferredCatalogRegistration {
                    key,
                    invalidation: AtomicU64::new(0),
                })
            });
            emit_update(
                startup_submit_id.as_str(),
                &tx_event,
                diagnostics.as_ref(),
                explicit_refresh,
                McpStartupUpdateEvent {
                    server: server_name.clone(),
                    startup_attempt_id: Some(startup_attempt_id.clone()),
                    refresh_id: refresh_id.clone(),
                    // A deferred server advertises its identical catalog now and
                    // starts on first use.
                    status: if deferred_catalog.is_some() {
                        McpStartupStatus::Ready
                    } else {
                        McpStartupStatus::Starting
                    },
                },
            )
            .await;
            let async_managed_client = AsyncManagedClient::new(
                server_name.clone(),
                server.clone(),
                cancel_token.clone(),
                tx_event.clone(),
                diagnostics.clone(),
                elicitation_requests.clone(),
                Arc::clone(&tool_plugin_provenance),
                runtime_context.clone(),
                client_elicitation_capability.clone(),
                supports_openai_form_elicitation,
                Arc::clone(&tool_catalog_revision),
                discover_tools,
                deferred_registration,
            );
            let server_name = server_name.clone();
            if let Some(catalog) = deferred_catalog {
                // The startup future stays unpolled until an operation needs it.
                manager
                    .clients
                    .insert(server_name.clone(), async_managed_client.with_deferred_catalog(catalog));
                reused_server_names.push(server_name);
                continue;
            }
            manager
                .clients
                .insert(server_name.clone(), async_managed_client.clone());
            let tx_event = tx_event.clone();
            let diagnostics = diagnostics.clone();
            let submit_id = startup_submit_id.clone();
            let server_attempt_id = startup_attempt_id.clone();
            let server_refresh_id = refresh_id.clone();
            let (terminal, observation) = tokio::sync::oneshot::channel();
            terminal_observations.push(observation);
            join_set.spawn(async move {
                let mut outcome = async_managed_client.initial_startup_result().await;
                if cancel_token.is_cancelled() {
                    outcome = Err(StartupOutcomeError::Cancelled);
                }
                let status = match outcome {
                    Ok(()) => StartupTerminalStatus::Ready,
                    Err(StartupOutcomeError::Cancelled) => StartupTerminalStatus::Cancelled,
                    Err(error) => StartupTerminalStatus::Failed {
                        status_error: mcp_init_error_display(server_name.as_str(), &error),
                        summary_error: startup_outcome_error_message(error),
                    },
                };

                let event = Event {
                    id: submit_id,
                    msg: EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
                        server: server_name.clone(),
                        startup_attempt_id: Some(server_attempt_id),
                        refresh_id: server_refresh_id,
                        status: status.as_update(),
                    }),
                };
                record_mcp_diagnostic(diagnostics.as_ref(), &event, None, SystemTime::now()).await;
                let _ = terminal.send((server_name, status));
                crate::event_queue::send_startup_event(&tx_event, event, explicit_refresh).await;
            });
        }
        let startup_diagnostics_complete =
            ShutdownCompletion(manager.startup_diagnostics_complete.clone());
        tokio::spawn(async move {
            let outcomes = futures::future::join_all(terminal_observations).await;
            let Ok(outcomes) = outcomes.into_iter().collect::<Result<Vec<_>, _>>() else {
                // A panicked observer cannot yield a complete summary.
                warn!("MCP startup observer did not report a terminal result");
                return;
            };
            let mut summary = McpStartupCompleteEvent {
                startup_attempt_id: Some(startup_attempt_id),
                refresh_id,
                ready: reused_server_names,
                ..Default::default()
            };
            for (server_name, status) in outcomes {
                match status {
                    StartupTerminalStatus::Ready => summary.ready.push(server_name),
                    StartupTerminalStatus::Cancelled => summary.cancelled.push(server_name),
                    StartupTerminalStatus::Failed {
                        summary_error,
                        ..
                    } => {
                        summary.failed.push(McpStartupFailure {
                            server: server_name,
                            error: summary_error,
                        });
                    }
                }
            }
            let event = Event {
                id: startup_submit_id,
                msg: EventMsg::McpStartupComplete(summary),
            };
            record_mcp_diagnostic(diagnostics.as_ref(), &event, None, SystemTime::now()).await;
            // Writer retirement need not wait for a stalled live consumer.
            drop(startup_diagnostics_complete);
            // Preserve update-before-summary order on the live event stream.
            let _ = join_set.join_all().await;
            crate::event_queue::send_startup_event(&tx_event, event, explicit_refresh).await;
        });
        manager
    }

    /// Settle all configured startups before freezing a turn's catalog. Each
    /// client owns its startup/tool-discovery deadlines and cancellation; join
    /// them concurrently rather than imposing a readiness-dependent short poll.
    pub async fn wait_for_startup(&self) {
        // Deferred servers already advertise their catalog; waiting would start them.
        let server_names = self
            .clients
            .iter()
            .filter(|(_, client)| !client.is_deferred_unstarted())
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        self.wait_for_startup_for_servers(&server_names).await;
    }

    /// Explicit capability requests wait only for their servers, without making
    /// unrelated optional discovery a prerequisite for the request.
    pub async fn wait_for_startup_for_servers(&self, server_names: &[String]) {
        let server_names = server_names.iter().collect::<HashSet<_>>();
        futures::future::join_all(
            self.clients
                .iter()
                .filter(|(name, _)| server_names.contains(name))
                .map(|(name, client)| {
                    let config = self.server_definitions.get(name);
                    let startup = config
                        .and_then(|config| config.startup_timeout_sec)
                        .unwrap_or(crate::rmcp_client::DEFAULT_STARTUP_TIMEOUT);
                    let discovery = config
                        .and_then(|config| config.tool_timeout_sec)
                        .unwrap_or(crate::rmcp_client::DEFAULT_TOOL_TIMEOUT);
                    // Bound setup preceding the client's own timers too. Do not cancel
                    // shared startup: a late server can enter the next turn's snapshot.
                    tokio::time::timeout(startup.saturating_add(discovery), client.client())
                }),
        )
        .await;
    }

    /// Waits for every required server and reports their startup failures together.
    ///
    /// Callers must make the manager reachable to request handlers before awaiting this method,
    /// because server initialization may require client elicitation.
    pub async fn validate_required_servers(&self) -> Result<()> {
        let failures = async {
            let mut failures = Vec::new();
            for server_name in &self.required_servers {
                let Some(async_managed_client) = self.clients.get(server_name).cloned() else {
                    failures.push(McpStartupFailure {
                        server: server_name.clone(),
                        error: format!("required MCP server `{server_name}` was not initialized"),
                    });
                    continue;
                };

                match async_managed_client.client().await {
                    Ok(_) => {}
                    Err(error) => failures.push(McpStartupFailure {
                        server: server_name.clone(),
                        error: startup_outcome_error_message(error),
                    }),
                }
            }
            failures
        }
        .instrument(info_span!(
            "session_init.required_mcp_wait",
            otel.name = "session_init.required_mcp_wait",
            session_init.required_mcp_server_count = self.required_servers.len(),
        ))
        .await;
        if failures.is_empty() {
            return Ok(());
        }

        let details = failures
            .iter()
            .map(|failure| format!("{}: {}", failure.server, failure.error))
            .collect::<Vec<_>>()
            .join("; ");
        Err(anyhow!(
            "required MCP servers failed to initialize: {details}"
        ))
    }

    pub fn new_uninitialized_with_permission_profile(
        approval_policy: &Constrained<AskForApproval>,
        permission_profile: &PermissionProfile,
        prefix_mcp_tool_names: bool,
    ) -> Self {
        Self {
            clients: HashMap::new(),
            server_definitions: HashMap::new(),
            server_metadata: HashMap::new(),
            required_servers: Vec::new(),
            tool_plugin_provenance: Arc::new(ToolPluginProvenance::default()),
            tool_catalog_revision: Arc::new(AtomicU64::new(0)),
            tool_catalog_cache: StdMutex::new(None),
            prefix_mcp_tool_names,
            elicitation_requests: ElicitationRequestManager::new(
                approval_policy.value(),
                permission_profile.clone(),
                /*lifecycle*/ None,
                ElicitationRequestRouter::default(),
            ),
            client_reuse_context: ClientReuseContext {
                runtime_context: McpRuntimeContext::uninitialized(),
                client_elicitation_capability: ElicitationCapability::default(),
                supports_openai_form_elicitation: false,
                discover_tools: true,
            },
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: tokio::sync::watch::channel(false).0,
            startup_diagnostics_complete: tokio::sync::watch::channel(true).0,
        }
    }

    pub fn has_servers(&self) -> bool {
        !self.clients.is_empty()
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
    pub fn tool_catalog_revision(&self) -> u64 {
        for client in self.clients.values() {
            // Revoke invalid donor snapshots before reusing an aggregate.
            client.deferred_snapshot();
        }
        self.tool_catalog_revision.load(Ordering::Acquire)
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

    pub(crate) fn shares_status_client(&self, previous: &Self, server: &str) -> bool {
        self.clients.get(server).zip(previous.clients.get(server)).is_some_and(
            |(current, previous)| Arc::ptr_eq(&current.manager_owners, &previous.manager_owners),
        )
    }

    pub(crate) async fn can_retain_status_client(&self, server: &str) -> bool {
        let Some(owner) = self.clients.get(server) else {
            return false;
        };
        let Ok(client) = owner.client().await else {
            return false;
        };
        client.client.is_healthy().await
            && client.current_catalog().is_some_and(|catalog| catalog.supports_status_session_reuse)
    }

    pub(crate) fn retain_status_client(&mut self, server: &str) {
        self.clients.retain(|name, client| {
            if name == server {
                true
            } else {
                client.release_manager_without_shutdown();
                false
            }
        });
        self.server_definitions.retain(|name, _| name == server);
        self.server_metadata.retain(|name, _| name == server);
        self.required_servers.retain(|name| name == server);
        *self.tool_catalog_cache.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner) =
            None;
    }

    pub(crate) fn status_scope_matches(
        &self,
        name: &str,
        config: &crate::McpConfig,
        runtime: &McpRuntimeContext,
    ) -> bool {
        let scope = &self.client_reuse_context;
        self.server_definitions.get(name).is_some_and(|definition| {
            scope.runtime_context.is_compatible_with(runtime)
                && scope.runtime_context.server_scope_matches(runtime, definition)
                && scope.client_elicitation_capability == config.client_elicitation_capability
                && self.prefix_mcp_tool_names == config.prefix_mcp_tool_names
                && self.elicitation_requests.approval_policy.lock()
                    .is_ok_and(|policy| *policy == config.approval_policy.value())
        })
    }

    pub(crate) async fn refresh_status_tools(
        &self,
        server: &str,
    ) -> Result<(), StatusCatalogRefreshError> {
        let failure = || StatusCatalogRefreshError::Listing(McpServerCollectionError::new(
            server.to_owned(),
            "MCP tool discovery failed on the retained connection",
        ));
        let owner = self.clients.get(server).ok_or(StatusCatalogRefreshError::Disconnected)?;
        let client = owner.client().await.map_err(|_| StatusCatalogRefreshError::Disconnected)?;
        if !client.client.is_healthy().await {
            return Err(StatusCatalogRefreshError::Disconnected);
        }
        tokio::time::timeout(client.tool_timeout, async {
            let _publication = client.catalog_refresh_lock.lock().await;
            let catalog = client.current_catalog().ok_or_else(failure)?;
            let tools = if catalog.server_supports_tools_capability {
                crate::rmcp_client::list_tools_for_status_client(server, &client, &catalog)
                    .await
                    .map_err(|error| if codex_rmcp_client::is_transport_failure(&error) {
                        StatusCatalogRefreshError::Disconnected
                    } else {
                        failure()
                    })?
            } else {
                Vec::new()
            };
            client
                .commit_tools(tools, &self.tool_catalog_revision)
                .map_err(|_| failure())
        })
        .await
        .map_err(|_| StatusCatalogRefreshError::Listing(McpServerCollectionError::new(
            server.to_owned(),
            "MCP tool discovery timed out on the retained connection",
        )))?
    }

    pub(crate) async fn wait_for_status_tool_catalog(
        &self,
        server_name: &str,
    ) -> Result<(), McpServerCollectionError> {
        let diagnostic = |message| McpServerCollectionError::new(server_name.to_owned(), message);
        let client = self.clients.get(server_name)
            .ok_or_else(|| diagnostic("MCP tool startup is unavailable"))?;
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
        let Some(async_managed_client) = self.clients.get(server_name) else {
            return false;
        };

        let readiness = async {
            let Ok(client) = async_managed_client.client_for_operation().await else {
                return false;
            };
            client.client.is_healthy().await && client.current_catalog().is_some()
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

    /// Returns an immutable tool view, cached only when one revision covered the build.
    #[instrument(level = "trace", skip_all, fields(mcp_server_count = self.clients.len()))]
    pub async fn list_all_tools_snapshot(&self) -> Arc<Vec<ToolInfo>> {
        // Retry one raced build, but never wait indefinitely for a quiet interval.
        for retry in [true, false] {
            let revision = self.tool_catalog_revision();
            if let Some(tools) = self.cached_tool_catalog(revision) {
                return tools;
            }

            let tools = self.build_tool_catalog().await;
            if revision != self.tool_catalog_revision() {
                if retry {
                    tokio::task::yield_now().await;
                    continue;
                }
                // Each server returned an accepted catalog, but the aggregate
                // spans revisions. Return it to this caller only; never label it
                // with a clean revision or store it in the shared cache.
                return Arc::new(tools);
            }

            let tools = Arc::new(tools);
            *self
                .tool_catalog_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedToolCatalog {
                revision,
                tools: Arc::clone(&tools),
            });
            return tools;
        }
        unreachable!("the final aggregate attempt always returns")
    }

    fn cached_tool_catalog(&self, revision: u64) -> Option<Arc<Vec<ToolInfo>>> {
        self.tool_catalog_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|cached| cached.revision == revision)
            .map(|cached| Arc::clone(&cached.tools))
    }

    /// Returns all tools with model-visible names normalized.
    pub async fn list_all_tools(&self) -> Vec<ToolInfo> {
        self.list_all_tools_snapshot().await.as_ref().clone()
    }

    async fn build_tool_catalog(&self) -> Vec<ToolInfo> {
        let mut tools = Vec::new();
        let mut available_server_count = 0;
        let mut unavailable_server_count = 0;
        let mut listings = JoinSet::new();
        for (server_name, managed_client) in &self.clients {
            if !managed_client.startup_complete.load(Ordering::Acquire)
                && !managed_client.has_deferred_tools()
            {
                unavailable_server_count += 1;
                continue;
            }
            let server_name = server_name.clone();
            let managed_client = managed_client.clone();
            listings.spawn(async move {
                let has_deferred_tools = managed_client.has_deferred_tools();
                let startup_complete = managed_client
                    .startup_complete
                    .load(std::sync::atomic::Ordering::Acquire);
                let server_tools = managed_client
                    .listed_tools()
                    .instrument(trace_span!(
                        "list_tools_for_server",
                        server_name = %server_name,
                        has_deferred_tools,
                        startup_complete
                    ))
                    .await;
                (
                    server_name,
                    has_deferred_tools,
                    startup_complete,
                    server_tools,
                )
            });
        }
        while let Some(result) = listings.join_next().await {
            let Ok((server_name, has_deferred_tools, startup_complete, server_tools)) = result else {
                unavailable_server_count += 1;
                warn!("MCP server tool listing task failed");
                continue;
            };
            let Some(server_tools) = server_tools else {
                unavailable_server_count += 1;
                trace!(
                    server_name = %server_name,
                    has_deferred_tools,
                    startup_complete,
                    "MCP server tools unavailable while building tool list"
                );
                continue;
            };
            available_server_count += 1;
            tools.extend(
                server_tools
                    .into_iter()
                    .map(|tool| self.with_server_metadata(tool)),
            );
        }
        let tools = normalize_tools_for_model_with_prefix(tools, self.prefix_mcp_tool_names);
        trace!(
            available_server_count,
            unavailable_server_count,
            tool_count = tools.len(),
            "built MCP tool list"
        );
        tools
    }

    /// Returns the current information for one raw tool name without rebuilding
    /// the aggregate catalog for every configured server.
    pub async fn tool_info(&self, server_name: &str, tool_name: &str) -> Option<ToolInfo> {
        let managed_client = self.clients.get(server_name)?;
        managed_client
            .tool_info(tool_name)
            .await
            .map(|tool| self.with_server_metadata(tool))
    }

    pub async fn list_all_resources(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(include_server, None).await
    }

    /// Returns complete ordered pages through the first raw URI prefix match.
    /// An unvisited suffix has the server's opaque continuation cursor.
    pub async fn list_resources_through_uri_prefix(
        &self,
        server: &str,
        uri_prefix: &str,
    ) -> McpServerCollection<ListResourcesResult> {
        self.list_resources_with_stop(|candidate| candidate == server, Some(uri_prefix))
            .await
    }

    async fn list_resources_with_stop(
        &self,
        include_server: impl Fn(&str) -> bool,
        uri_prefix: Option<&str>,
    ) -> McpServerCollection<ListResourcesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        let clients_snapshot = &self.clients;

        for (server_name, async_managed_client) in clients_snapshot
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let uri_prefix = uri_prefix.map(str::to_owned);
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let client = &managed_client.client;
                let result = collect_resource_pages(
                    managed_client.tool_timeout,
                    |page: &[rmcp::model::Resource]| {
                        uri_prefix.as_deref().is_some_and(|prefix| {
                            page.iter().any(|resource| resource.uri.starts_with(prefix))
                        })
                    },
                    |cursor, remaining| {
                        async move {
                            let params = cursor.map(|cursor| {
                                PaginatedRequestParams::default().with_cursor(Some(cursor))
                            });
                            let page = client
                                .list_resources(params, Some(remaining))
                                .await?;
                            Ok((page.resources, page.next_cursor))
                        }
                    },
                )
                .await
                .map(|(resources, next_cursor, meta)| {
                    Some(ListResourcesResult {
                        result_type: None,
                        meta,
                        next_cursor,
                        ttl_ms: None,
                        cache_scope: None,
                        resources,
                    })
                });
                (server_name, result)
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(resources))))) => {
                    task_servers.remove(&task_id);
                    if let Some(message) = resources
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("codex/collectionError"))
                        .and_then(JsonValue::as_str)
                    {
                        collection
                            .errors
                            .push(McpServerCollectionError::new(server_name.clone(), message));
                    }
                    collection.results.insert(server_name, resources);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!("Failed to list resources for MCP server '{server_name}': {err:#}");
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!("Task panic when listing resources for MCP server: {err:#}");
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns the first resource page from servers selected by
    /// `include_server`. Callers can continue an unfinished server catalog with
    /// [`Self::list_resources`] and that server's returned cursor.
    pub async fn list_resource_pages(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourcesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        for (server_name, async_managed_client) in self
            .clients
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let timeout = Some(managed_client.tool_timeout);
                let client = managed_client.client.clone();
                (
                    server_name,
                    client
                        .list_resources(/*params*/ None, timeout)
                        .await
                        .map(Some),
                )
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(page))))) => {
                    task_servers.remove(&task_id);
                    collection.results.insert(server_name, page);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!("Failed to list resources for MCP server '{server_name}': {err:#}");
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!("Task panic when listing resources for MCP server: {err:#}");
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns resource templates and sanitized per-server failures from
    /// servers selected by `include_server`.
    pub async fn list_all_resource_templates(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        let clients_snapshot = &self.clients;

        for (server_name, async_managed_client) in clients_snapshot
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let client = &managed_client.client;
                let result = collect_resource_pages(
                    managed_client.tool_timeout,
                    |_| false,
                    |cursor, remaining| {
                        async move {
                            let params = cursor.map(|cursor| {
                                PaginatedRequestParams::default().with_cursor(Some(cursor))
                            });
                            let page = client
                                .list_resource_templates(params, Some(remaining))
                                .await?;
                            Ok((page.resource_templates, page.next_cursor))
                        }
                    },
                )
                .await
                .map(|(resource_templates, next_cursor, meta)| {
                    Some(ListResourceTemplatesResult {
                        result_type: None,
                        meta,
                        next_cursor,
                        ttl_ms: None,
                        cache_scope: None,
                        resource_templates,
                    })
                });
                (server_name, result)
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(templates))))) => {
                    task_servers.remove(&task_id);
                    if let Some(message) = templates
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get("codex/collectionError"))
                        .and_then(JsonValue::as_str)
                    {
                        collection
                            .errors
                            .push(McpServerCollectionError::new(server_name.clone(), message));
                    }
                    collection.results.insert(server_name, templates);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        "Failed to list resource templates for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/templates/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!("Task panic when listing resource templates for MCP server: {err:#}");
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource-template listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Returns the first resource-template page from servers selected by
    /// `include_server`. Callers can continue an unfinished server catalog with
    /// [`Self::list_resource_templates`] and that server's returned cursor.
    pub async fn list_resource_template_pages(
        &self,
        include_server: impl Fn(&str) -> bool,
    ) -> McpServerCollection<ListResourceTemplatesResult> {
        let mut join_set = JoinSet::new();
        let mut collection = McpServerCollection::default();
        let mut task_servers = HashMap::new();

        for (server_name, async_managed_client) in self
            .clients
            .iter()
            .filter(|(server_name, _)| include_server(server_name))
        {
            let server_name = server_name.clone();
            let async_managed_client = async_managed_client.clone();
            let task_server = server_name.clone();
            let abort_handle = join_set.spawn(async move {
                let managed_client = match async_managed_client.client_for_operation().await {
                    Ok(client) => client,
                    Err(err) => return (server_name, Err(anyhow!("server unavailable: {err}"))),
                };
                let Some(catalog) = managed_client.current_catalog() else {
                    return (server_name, Err(anyhow!("MCP negotiated catalog is refreshing")));
                };
                if !catalog.server_supports_resources_capability {
                    return (server_name, Ok(None));
                }
                let timeout = Some(managed_client.tool_timeout);
                let client = managed_client.client.clone();
                (
                    server_name,
                    client
                        .list_resource_templates(None, timeout)
                        .await
                        .map(Some),
                )
            });
            task_servers.insert(abort_handle.id(), task_server);
        }

        while let Some(join_res) = join_set.join_next_with_id().await {
            match join_res {
                Ok((task_id, (_, Ok(None)))) => {
                    task_servers.remove(&task_id);
                }
                Ok((task_id, (server_name, Ok(Some(page))))) => {
                    task_servers.remove(&task_id);
                    collection.results.insert(server_name, page);
                }
                Ok((task_id, (server_name, Err(err)))) => {
                    task_servers.remove(&task_id);
                    warn!(
                        "Failed to list resource templates for MCP server '{server_name}': {err:#}"
                    );
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        format!("resources/templates/list failed: {err}"),
                    ));
                }
                Err(err) => {
                    warn!("Task panic when listing resource templates for MCP server: {err:#}");
                    let server_name = task_servers
                        .remove(&err.id())
                        .unwrap_or_else(|| "unknown".to_string());
                    collection.errors.push(McpServerCollectionError::new(
                        server_name,
                        "resource-template listing task failed",
                    ));
                }
            }
        }

        collection
    }

    /// Invoke the tool indicated by the (server, tool) pair.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> Result<CallToolResult> {
        self.call_tool_inner(
            server,
            tool,
            None,
            arguments,
            meta,
            ToolCallObservation::default(),
        )
        .await
    }

    /// Report when a transport attempt becomes possible for pre-dispatch
    /// compensation and turn cleanup. This is not a wire receipt.
    pub async fn call_tool_observing_dispatch(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        dispatch_started: &AtomicBool,
        on_dispatch: &(dyn Fn() + Sync),
    ) -> Result<CallToolResult> {
        self.call_tool_inner(
            server,
            tool,
            None,
            arguments,
            meta,
            ToolCallObservation {
                dispatch_started: Some(dispatch_started),
                on_dispatch: Some(on_dispatch),
                ..Default::default()
            },
        )
        .await
    }

    /// Match the approved model-facing contract against the catalog selected for dispatch.
    pub async fn call_tool_with_contract_observing_dispatch(
        &self,
        expected: &ToolInfo,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        dispatch_started: &AtomicBool,
        on_dispatch: &(dyn Fn() + Sync),
    ) -> Result<CallToolResult> {
        self.call_tool_inner(
            &expected.server_name,
            expected.tool.name.as_ref(),
            Some(expected),
            arguments,
            meta,
            ToolCallObservation {
                dispatch_started: Some(dispatch_started),
                on_dispatch: Some(on_dispatch),
                ..Default::default()
            },
        )
        .await
    }

    /// Bound a hook's call without losing transport custody at the wall cutoff.
    pub async fn call_tool_with_wall_deadline(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        deadline: tokio::time::Instant,
    ) -> Result<CallToolResult> {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("MCP hook timed out; remote effects may be unknown"));
        }
        let wall_timed_out = AtomicBool::new(false);
        let operation = self.call_tool_inner(
            server,
            tool,
            None,
            arguments,
            meta,
            ToolCallObservation {
                wall_timed_out: Some(&wall_timed_out),
                ..Default::default()
            },
        );
        tokio::pin!(operation);
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                // Publish the cause before dropping the call. Ordinary callers
                // dropping this future never set the flag.
                wall_timed_out.store(true, Ordering::Relaxed);
                Err(anyhow!("MCP hook timed out; remote effects may be unknown"))
            }
            result = &mut operation => result,
        }
    }

    async fn call_tool_inner(
        &self,
        server: &str,
        tool: &str,
        expected: Option<&ToolInfo>,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        observation: ToolCallObservation<'_>,
    ) -> Result<CallToolResult> {
        let client = self.client_by_name(server).await?;
        if !client.tool_filter.allows(tool) {
            return Err(anyhow!(
                "tool '{tool}' is disabled for MCP server '{server}'"
            ));
        }

        let catalog = client
            .current_catalog()
            .ok_or_else(|| anyhow!("MCP tool catalog for `{server}` is not current; no call was sent"))?;
        let contract = catalog
            .tools
            .iter()
            .find(|entry| entry.tool.name == tool)
            .ok_or_else(|| anyhow!("MCP tool `{server}/{tool}` is absent from the current catalog; no call was sent"))?;
        if let Some(expected) = expected {
            let wrapper = &self.clients[server];
            let live = self.with_server_metadata(wrapper.prepare_tool_for_model(contract.clone()));
            if !mcp_tool_contract_matches(expected, &live) {
                return Err(anyhow!("MCP tool contract for `{server}/{tool}` changed since authorization; no call was sent. Refresh discovery before retrying"));
            }
        }
        let input_validator = catalog
            .input_validator(tool, &contract.tool.input_schema)
            .await
            .with_context(|| format!("MCP tool `{server}/{tool}` advertises an invalid or unsupported input schema; no call was sent"))?;
        let empty_arguments = serde_json::Value::Object(serde_json::Map::new());
        let input = arguments.as_ref().unwrap_or(&empty_arguments);
        if !input.is_object() || !input_validator.is_valid(input) {
            return Err(McpInputContractError {
                server: server.to_owned(),
                tool: tool.to_owned(),
            }
            .into());
        }

        let validator = catalog
            .output_validator(tool, contract.tool.output_schema.as_ref())
            .await
            .with_context(|| format!("MCP tool `{server}/{tool}` advertises an invalid or unsupported output schema; no call was sent"))?;
        // Schema preparation can await a blocking worker. Do not send a call
        // under an approval checked against a catalog that has since changed.
        if !client.current_catalog().is_some_and(|current| {
            Arc::ptr_eq(&current, &catalog)
                || current.tools.iter().find(|entry| entry.tool.name == tool)
                    .is_some_and(|entry| mcp_tool_contract_matches(contract, entry))
        }) {
            return Err(anyhow!("MCP tool catalog for `{server}` changed before dispatch; no call was sent"));
        }
        let result: rmcp::model::CallToolResult = client
            .client
            .call_tool_observed(
                tool.to_string(),
                arguments,
                meta,
                Some(client.tool_timeout),
                observation,
            )
            .await
            .with_context(|| format!("tool call failed for `{server}/{tool}`"))?;
        let invalid_output = result.is_error != Some(true)
            && validator.is_some_and(|validator| {
                !result
                    .structured_content
                    .as_ref()
                    .is_some_and(|content| validator.is_valid(content))
            });

        let content = result
            .content
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "MCP tool `{server}/{tool}` completed but its content could not be encoded; the call was sent. Check its effects before retrying"
                )
            })?;

        let response = CallToolResult {
            content,
            structured_content: result.structured_content,
            is_error: result.is_error,
            meta: result.meta.and_then(|meta| serde_json::to_value(meta).ok()),
        };
        if invalid_output {
            return Err(McpOutputContractError {
                server: server.to_owned(),
                tool: tool.to_owned(),
                unvalidated_response: response,
            }
            .into());
        }
        Ok(response)
    }

    pub async fn server_supports_sandbox_state_meta_capability(
        &self,
        server: &str,
    ) -> Result<bool> {
        Ok(self
            .client_by_name(server)
            .await?
            .current_catalog()
            .ok_or_else(|| anyhow!("MCP negotiated catalog is refreshing"))?
            .server_supports_sandbox_state_meta_capability)
    }

    /// List resources from the specified server.
    pub async fn list_resources(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourcesResult> {
        let managed = self.client_by_name(server).await?;
        let timeout = Some(managed.tool_timeout);

        managed
            .client
            .list_resources(params, timeout)
            .await
            .with_context(|| format!("resources/list failed for `{server}`"))
    }

    /// List resource templates from the specified server.
    pub async fn list_resource_templates(
        &self,
        server: &str,
        params: Option<PaginatedRequestParams>,
    ) -> Result<ListResourceTemplatesResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = Some(managed.tool_timeout);

        client
            .list_resource_templates(params, timeout)
            .await
            .with_context(|| format!("resources/templates/list failed for `{server}`"))
    }

    /// Read a resource from the specified server.
    pub async fn read_resource(
        &self,
        server: &str,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult> {
        let managed = self.client_by_name(server).await?;
        let client = managed.client.clone();
        let timeout = Some(managed.tool_timeout);
        let uri = params.uri.clone();

        client
            .read_resource(params, timeout)
            .await
            .with_context(|| format!("resources/read failed for `{server}` ({uri})"))
    }

    /// Returns initialized stdio server presentation metadata.
    pub(crate) async fn list_available_server_infos(&self) -> HashMap<String, McpServerInfo> {
        let mut server_infos = HashMap::new();
        for (server_name, client) in &self.clients {
            if !client.startup_complete.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(managed_client) = client.client().await
                && let Some(catalog) = managed_client.current_catalog()
            {
                server_infos.insert(server_name.clone(), catalog.server_info.as_ref().clone());
            }
        }
        server_infos
    }

    fn with_server_metadata(&self, mut tool: ToolInfo) -> ToolInfo {
        let Some(metadata) = self.server_metadata.get(&tool.server_name) else {
            tool.supports_parallel_tool_calls = false;
            return tool;
        };

        tool.supports_parallel_tool_calls = metadata.supports_parallel_tool_calls;
        tool
    }

    async fn client_by_name(&self, name: &str) -> Result<ManagedClient> {
        let client = self.clients
            .get(name)
            .ok_or_else(|| anyhow!("unknown MCP server '{name}'"))?;
        client.client_for_operation()
            .await
            .context("failed to get client")
    }

}

/// Callable aliases are assigned at aggregate presentation time; they do not
/// determine the provider contract or carry authority across a catalog change.
pub fn mcp_tool_contract_matches(sampled: &ToolInfo, live: &ToolInfo) -> bool {
    sampled.server_name == live.server_name
        && sampled.supports_parallel_tool_calls == live.supports_parallel_tool_calls
        && sampled.tool == live.tool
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

async fn emit_update(
    submit_id: &str,
    tx_event: &Sender<Event>,
    diagnostics: Option<&McpDiagnostics>,
    explicit_refresh: bool,
    update: McpStartupUpdateEvent,
) {
    let event = Event {
        id: submit_id.to_owned(),
        msg: EventMsg::McpStartupUpdate(update),
    };
    record_mcp_diagnostic(diagnostics, &event, None, SystemTime::now()).await;
    crate::event_queue::send_startup_event(tx_event, event, explicit_refresh).await;
}

pub(crate) async fn record_mcp_diagnostic(
    diagnostics: Option<&McpDiagnostics>,
    event: &Event,
    parent_mcp_startup_attempt_id: Option<&str>,
    observed_at: SystemTime,
) {
    if let Some(record) = diagnostics
        && let Some(msg) = redacted_mcp_diagnostic(&event.msg)
    {
        record(
            Event {
                id: event.id.clone(),
                msg,
            },
            parent_mcp_startup_attempt_id.map(str::to_owned),
            observed_at,
        )
        .await;
    }
}

/// Persist only explicit MCP diagnostic fields. Transport-generated errors
/// and progress notes may contain URLs, credentials, or server output.
pub fn redacted_mcp_diagnostic(event: &EventMsg) -> Option<EventMsg> {
    const REDACTED_FAILURE: &str = "MCP startup failed";
    match event {
        EventMsg::McpStartupUpdate(update) => {
            let status = match &update.status {
                McpStartupStatus::Starting => McpStartupStatus::Starting,
                McpStartupStatus::Ready => McpStartupStatus::Ready,
                McpStartupStatus::Failed { .. } => McpStartupStatus::Failed {
                    error: REDACTED_FAILURE.to_owned(),
                },
                McpStartupStatus::Cancelled => McpStartupStatus::Cancelled,
            };
            Some(EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
                server: update.server.clone(),
                startup_attempt_id: update.startup_attempt_id.clone(),
                refresh_id: update.refresh_id.clone(),
                status,
            }))
        }
        EventMsg::McpStartupComplete(summary) => {
            Some(EventMsg::McpStartupComplete(McpStartupCompleteEvent {
                startup_attempt_id: summary.startup_attempt_id.clone(),
                refresh_id: summary.refresh_id.clone(),
                ready: summary.ready.clone(),
                cancelled: summary.cancelled.clone(),
                failed: summary
                    .failed
                    .iter()
                    .map(|failure| McpStartupFailure {
                        server: failure.server.clone(),
                        error: REDACTED_FAILURE.to_owned(),
                    })
                    .collect(),
            }))
        }
        EventMsg::McpToolCallProgress(progress) => Some(EventMsg::McpToolCallProgress(
            codex_protocol::protocol::McpToolCallProgressEvent {
                call_id: progress.call_id.clone(),
                message: "MCP tool progress".to_owned(),
                progress: progress.progress.filter(|value| value.is_finite()),
                total: progress.total.filter(|value| value.is_finite()),
            },
        )),
        _ => None,
    }
}

fn mcp_init_error_display(server_name: &str, err: &StartupOutcomeError) -> String {
    if err.is_timeout() {
        format!(
            "MCP client for `{server_name}` timed out during startup: {err}. Check `startup_timeout_sec` for initialization and `tool_timeout_sec` for tool discovery."
        )
    } else {
        format!("MCP client for `{server_name}` failed to start: {err:#}")
    }
}

fn startup_outcome_error_message(error: StartupOutcomeError) -> String {
    match error {
        StartupOutcomeError::Cancelled => "MCP startup cancelled".to_string(),
        StartupOutcomeError::Failed { error, .. }
        | StartupOutcomeError::InvalidConfiguration { error } => error,
    }
}

