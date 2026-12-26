//! Owns bringing one MCP server from configuration to an initialized client.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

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
use futures::future::FutureExt;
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

use crate::connection_manager::DeferredCatalogRegistration;
use crate::connection_manager::LiveDeferredCatalog;
use crate::connection_manager::McpDiagnostics;
use crate::connection_manager::record_mcp_diagnostic;
use crate::elicitation::ElicitationRequestManager;
use crate::mcp::ToolPluginProvenance;
use crate::runtime::McpRuntimeContext;
use crate::tools::ToolFilter;
use crate::tools::filter_tools;
use super::MCP_SERVER_NAME_PATTERN;
use super::ManagedClient;
use super::ManagedClientFuture;
use super::StartupOutcomeError;
use super::is_valid_mcp_server_name;
use super::retire_rmcp_client;
use super::tool_catalog::list_tools_for_session_uncached;
use super::tool_catalog::negotiated_catalog;
use super::tool_catalog::spawn_tool_catalog_refresh_worker;

pub const OPENAI_FORM_CAPABILITY: &str = "openai/form";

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

pub(super) struct ManagedClientStartup {
    pub(super) server_name: String,
    pub(super) server: McpServerConfig,
    pub(super) tx_event: Sender<Event>,
    pub(super) diagnostics: Option<McpDiagnostics>,
    pub(super) elicitation_requests: ElicitationRequestManager,
    pub(super) runtime_context: McpRuntimeContext,
    pub(super) client_elicitation_capability: ElicitationCapability,
    pub(super) supports_openai_form_elicitation: bool,
    pub(super) tool_catalog_revision: Arc<AtomicU64>,
    pub(super) cancel_token: CancellationToken,
    pub(super) provenance: Arc<ToolPluginProvenance>,
    pub(super) deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    pub(super) startup_complete: Arc<AtomicBool>,
    pub(super) discover_tools: bool,
}

impl ManagedClientStartup {
    pub(super) fn start(self) -> ManagedClientFuture {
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
            let startup = async {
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
            .or_cancel(&cancel_token_for_fut);
            let outcome = match std::panic::AssertUnwindSafe(startup).catch_unwind().await {
                Ok(result) => match result {
                    Ok(result) => result,
                    Err(CancelErr::Cancelled) => Err(StartupOutcomeError::Cancelled),
                },
                Err(_) => Err(StartupOutcomeError::Failed {
                    error: "MCP startup task failed".to_owned(),
                    is_timeout: false,
                }),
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

fn validate_mcp_server_name(server_name: &str) -> Result<()> {
    if !is_valid_mcp_server_name(server_name) {
        return Err(anyhow!(
            "Invalid MCP server name '{server_name}': must match pattern {MCP_SERVER_NAME_PATTERN}"
        ));
    }
    Ok(())
}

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
                    warn!(target: super::LOG_TARGET, %error, "MCP client construction owner could not confirm retirement");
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

#[instrument(target = "codex_mcp::rmcp_client", level = "trace", skip_all, fields(server_name = %server_name))]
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
            transport_closed: std::sync::OnceLock::new(),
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

#[instrument(target = "codex_mcp::rmcp_client", level = "trace", skip_all, fields(server_name = %server_name))]
async fn make_rmcp_client(
    server_name: &str,
    config: McpServerConfig,
    runtime_context: McpRuntimeContext,
    startup_deadline: TokioInstant,
) -> Result<RmcpClient, StartupOutcomeError> {
    RmcpClient::new_stdio_client(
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
