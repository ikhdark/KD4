//! Manager construction, client reuse, startup observations and diagnostics.

mod diagnostics;

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use super::McpConnectionManager;
use super::ShutdownCompletion;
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
pub use diagnostics::McpDiagnosticFuture;
pub use diagnostics::McpStartupOrigin;
pub use diagnostics::redacted_mcp_diagnostic;
pub(crate) use diagnostics::McpDiagnostics;
pub(crate) use diagnostics::record_mcp_diagnostic;
use diagnostics::emit_update;

#[derive(Clone)]
pub(super) struct ClientReuseContext {
    runtime_context: McpRuntimeContext,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    discover_tools: bool,
}

impl ClientReuseContext {
    pub(super) fn serves(&self, context: &McpRuntimeContext, server: &McpServerConfig) -> bool {
        self.discover_tools && self.runtime_context.server_scope_matches(context, server)
    }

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

/// What a manager takes over from the one before it.
enum ReusableClient<'a> {
    /// It works, or starts on its first use.
    Ready(&'a AsyncManagedClient),
    /// Its start goes on.
    Starting(&'a AsyncManagedClient),
}

impl McpConnectionManager {
    async fn reusable_client(
        &self,
        server_name: &str,
        server: &McpServerConfig,
    ) -> Option<ReusableClient<'_>> {
        if !self.tool_plugin_provenance.admits(server_name) { return None; }
        let previous_server = self.server_definitions.get(server_name)?;
        let client = self.clients.get(server_name)?;
        if previous_server == server && client.is_deferred_unstarted() {
            // Reuse the unstarted deferred owner; a health check would start it.
            return Some(ReusableClient::Ready(client));
        }
        if previous_server != server {
            return None;
        }
        if !client.startup_complete.load(Ordering::Acquire) {
            return Some(ReusableClient::Starting(client));
        }
        let ready = client.client().await.ok()?;
        if ready.client.is_lost().await {
            return None;
        }
        Some(ReusableClient::Ready(client))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        mcp_servers: &HashMap<String, McpServerConfig>,
        approval_policy: &Constrained<AskForApproval>,
        startup_origin: impl Into<McpStartupOrigin>,
        tx_event: Sender<Event>,
        startup_cancellation_token: CancellationToken,
        runtime_context: McpRuntimeContext,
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
            runtime_context,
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
        runtime_context: McpRuntimeContext,
        client_elicitation_capability: ElicitationCapability,
        supports_openai_form_elicitation: bool,
        tool_plugin_provenance: ToolPluginProvenance,
        elicitation_lifecycle: Option<crate::ElicitationLifecycle>,
        elicitation_router: ElicitationRequestRouter,
        previous_manager: Option<&McpConnectionManager>,
        discover_tools: bool,
        defer_optional_servers: bool,
    ) -> Self {
        let admitted = |name: &str| tool_plugin_provenance.admits(name);
        let mut required_servers = mcp_servers
            .iter()
            .filter(|(name, server)| admitted(name) && server.enabled && server.required)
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
        });
        let elicitation_requests = if let Some(previous) = reusable_previous_manager {
            previous.elicitation_requests.for_startup(&elicitation_router)
        } else {
            ElicitationRequestManager::new(
                approval_policy.value(),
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
        // Own each manager lease before any later constructor await. If construction
        // is cancelled, the ordinary manager Drop releases even partially adopted clients.
        let mut manager = Self {
            clients: HashMap::new(),
            server_definitions: mcp_servers.clone(),
            server_metadata: HashMap::new(),
            required_servers,
            tool_plugin_provenance: Arc::clone(&tool_plugin_provenance),
            tool_catalog_revision: Arc::clone(&tool_catalog_revision),
            tool_catalog_cache: StdMutex::new(None),
            elicitation_requests: elicitation_requests.clone(),
            client_reuse_context,
            restarts: previous_manager
                .map(|previous| previous.restarts.clone())
                .unwrap_or_default(),
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: tokio::sync::watch::channel(false).0,
            startup_diagnostics_complete: tokio::sync::watch::channel(diagnostics.is_none()).0,
        };
        for (server_name, server) in mcp_servers.iter().filter(|(name, server)| tool_plugin_provenance.admits(name) && server.enabled)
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
            let (retained, is_starting) = match reusable_client {
                Some(ReusableClient::Ready(client)) => (client.retain_for_manager(), false),
                // A reload by the user is the way to end a start that hangs.
                Some(ReusableClient::Starting(client)) if !explicit_refresh => {
                    (client.retain_for_manager(), true)
                }
                Some(ReusableClient::Starting(_)) | None => (None, false),
            };
            let retained = retained.map(|mut client| {
                client.tool_plugin_provenance = Arc::clone(&tool_plugin_provenance);
                client
            });
            if let Some(client) = retained.as_ref().filter(|_| !is_starting) {
                manager.clients.insert(server_name.clone(), client.clone());
                reused_server_names.push(server_name.clone());
                continue;
            }
            if retained.is_none() {
                let previous_client = previous_manager
                    .filter(|previous| {
                        !explicit_refresh
                            && previous.server_definitions.get(server_name) == Some(server)
                    })
                    .and_then(|previous| previous.clients.get(server_name));
                match previous_client {
                    Some(client) if client.is_lost().await => {
                        manager.restarts.note_restart(server_name, client.has_started());
                    }
                    _ => manager.restarts.note_start(server_name),
                }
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
                ));
            let deferred_catalog = match deferred_key
                .as_ref()
                .filter(|_| retained.is_none() && runtime_context.defers_optional_stdio_startup())
            {
                Some(key) => find_deferred_catalog(key).await,
                None => None,
            };
            emit_update(
                startup_submit_id.as_str(),
                &tx_event,
                diagnostics.as_ref(),
                explicit_refresh,
                McpStartupUpdateEvent {
                    server: server_name.clone(),
                    startup_attempt_id: startup_attempt_id.clone(),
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
            let outlives_limit = defer_optional_servers && !server.required;
            let async_managed_client = retained.unwrap_or_else(|| AsyncManagedClient::new(
                server_name.clone(),
                server.clone(),
                cancel_token,
                tx_event.clone(),
                diagnostics.clone(),
                elicitation_requests.clone(),
                Arc::clone(&tool_plugin_provenance),
                runtime_context.clone(),
                client_elicitation_capability.clone(),
                supports_openai_form_elicitation,
                Arc::clone(&tool_catalog_revision),
                discover_tools,
                deferred_key,
                outlives_limit,
            ));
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
                let outcome = async_managed_client.client_within_limit().await.map(|_| ());
                let goes_on = matches!(outcome, Err(StartupOutcomeError::StillStarting { .. }));
                let status = terminal_status(&server_name, &async_managed_client, outcome);
                let update = McpStartupUpdateEvent {
                    server: server_name.clone(),
                    startup_attempt_id: server_attempt_id,
                    refresh_id: server_refresh_id,
                    status: status.as_update(),
                };
                let event = Event {
                    id: submit_id.clone(),
                    msg: EventMsg::McpStartupUpdate(update.clone()),
                };
                record_mcp_diagnostic(diagnostics.as_ref(), &event, SystemTime::now()).await;
                let _ = terminal.send((server_name.clone(), status));
                crate::event_queue::send_startup_event(&tx_event, event, explicit_refresh).await;
                if goes_on {
                    // The summary does not wait for it, but the client hears how the start ended.
                    tokio::spawn(async move {
                        let outcome = async_managed_client.client().await.map(|_| ());
                        let status = terminal_status(&server_name, &async_managed_client, outcome);
                        emit_update(
                            submit_id.as_str(),
                            &tx_event,
                            diagnostics.as_ref(),
                            explicit_refresh,
                            McpStartupUpdateEvent { status: status.as_update(), ..update },
                        )
                        .await;
                    });
                }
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
                startup_attempt_id,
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
            record_mcp_diagnostic(diagnostics.as_ref(), &event, SystemTime::now()).await;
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
                    tokio::time::timeout(startup.saturating_add(discovery), client.ready(discovery))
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
                        error: error.for_user(),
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
}

fn terminal_status(
    server_name: &str,
    client: &AsyncManagedClient,
    outcome: Result<(), StartupOutcomeError>,
) -> StartupTerminalStatus {
    match outcome {
        _ if client.cancel_token.is_cancelled() => StartupTerminalStatus::Cancelled,
        Ok(()) => StartupTerminalStatus::Ready,
        Err(StartupOutcomeError::Cancelled) => StartupTerminalStatus::Cancelled,
        Err(error) => StartupTerminalStatus::Failed {
            status_error: mcp_init_error_display(server_name, &error),
            summary_error: error.for_user(),
        },
    }
}

fn mcp_init_error_display(server_name: &str, err: &StartupOutcomeError) -> String {
    let reason = err.for_user();
    if matches!(err, StartupOutcomeError::StillStarting { .. }) {
        format!("MCP client for `{server_name}`: {reason}")
    } else if err.is_timeout() {
        format!(
            "MCP client for `{server_name}` timed out during startup: {reason}. Check `startup_timeout_sec` for initialization and `tool_timeout_sec` for tool discovery."
        )
    } else {
        format!("MCP client for `{server_name}` failed to start: {reason}")
    }
}
