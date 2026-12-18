//! Manager construction, client reuse, startup observations and diagnostics.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use super::McpConnectionManager;
use super::ShutdownCompletion;
use super::deferred_catalog::DeferredCatalogRegistration;
use super::deferred_catalog::deferred_catalog_key;
use super::deferred_catalog::find_deferred_catalog;
use crate::elicitation::ElicitationRequestManager;
use crate::elicitation::ElicitationRequestRouter;
use crate::mcp::ToolPluginProvenance;
use crate::rmcp_client::AsyncManagedClient;
use crate::rmcp_client::StartupOutcomeError;
use crate::runtime::McpRuntimeContext;
use crate::server::McpServerMetadata;
use anyhow::Result;
use anyhow::anyhow;
use async_channel::Sender;
use codex_config::Constrained;
use codex_config::McpServerConfig;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupCompleteEvent;
use codex_protocol::protocol::McpStartupFailure;
use codex_protocol::protocol::McpStartupStatus;
use codex_protocol::protocol::McpStartupUpdateEvent;
use codex_protocol::protocol::new_mcp_startup_attempt_id;
use rmcp::model::ElicitationCapability;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::info_span;
use tracing::warn;

#[derive(Clone)]
pub(super) struct ClientReuseContext {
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
            // Ad hoc status clients are never catalog donors for threads.
            let deferred_key = (discover_tools && !server.required && defer_optional_servers)
                .then(|| deferred_catalog_key(
                    server_name,
                    server,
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
                warn!(
                    target: "codex_mcp::connection_manager",
                    "MCP startup observer did not report a terminal result"
                );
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
            target: "codex_mcp::connection_manager",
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
