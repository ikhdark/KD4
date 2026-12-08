//! RMCP client lifecycle for MCP server connections.
//!
//! This module owns startup of individual RMCP clients: building the transport,
//! initializing the server, listing raw tools, applying per-server tool filters,
//! and exposing cached Codex Apps tools while a client is still connecting.
//! Higher-level aggregation and resource/tool APIs live in
//! [`crate::connection_manager`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use crate::codex_apps::normalize_codex_apps_callable_name;
use crate::codex_apps::normalize_codex_apps_callable_namespace;
use crate::codex_apps::normalize_codex_apps_tool_title;
use crate::codex_apps_cache::CodexAppsToolsCacheContext;
use crate::codex_apps_cache::CodexAppsToolsFetchSource;
use crate::connection_manager::DeferredCatalogRegistration;
use crate::connection_manager::LiveDeferredCatalog;
use crate::connection_manager::McpDiagnostics;
use crate::connection_manager::record_mcp_diagnostic;
use crate::elicitation::ElicitationRequestManager;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;
use crate::mcp::ToolPluginProvenance;
use crate::mcp::auth::McpStatusAuthCheck;
use crate::runtime::McpRuntimeContext;
use crate::runtime::emit_duration;
use crate::server::EffectiveMcpServer;
use crate::tools::ToolFilter;
use crate::tools::ToolInfo;
use crate::tools::filter_tools;
use crate::tools::tool_with_model_visible_input_schema;
use anyhow::Result;
use anyhow::anyhow;
use arc_swap::ArcSwap;
use async_channel::Receiver;
use async_channel::Sender;
use codex_api::SharedAuthProvider;
use codex_async_utils::CancelErr;
use codex_async_utils::OrCancelExt;
use codex_config::McpServerConfig;
use codex_config::McpServerTransportConfig;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_exec_server::HttpClient;
use codex_exec_server::ReqwestHttpClient;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::decode_tool_call_progress_token;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpStartupFailureReason;
use codex_protocol::protocol::McpStartupStatus;
use codex_protocol::protocol::McpStartupUpdateEvent;
use codex_protocol::protocol::McpToolCallProgressEvent;
use codex_protocol::protocol::new_mcp_startup_attempt_id;
use codex_protocol::schema_validation::check_input_schema;
use codex_rmcp_client::ExecutorStdioServerLauncher;
use codex_rmcp_client::LocalStdioServerLauncher;
use codex_rmcp_client::RmcpClient;
use codex_rmcp_client::SendProgress;
use codex_rmcp_client::SendResourceChanged;
use codex_rmcp_client::SendToolListChanged;
use codex_rmcp_client::StdioServerLauncher;
use codex_rmcp_client::ToolWithConnectorId;
use codex_rmcp_client::is_authentication_required_error;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use rmcp::model::ClientCapabilities;
use rmcp::model::ElicitationCapability;
use rmcp::model::Implementation;
use rmcp::model::InitializeRequestParams;
use rmcp::model::InitializeResult;
use rmcp::model::JsonObject;
use rmcp::model::NumberOrString;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ProgressNotificationParam;
use rmcp::model::ProtocolVersion;
use rmcp::model::Tool as RmcpTool;
use tokio::sync::oneshot;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::instrument;
use tracing::warn;

const MCP_SERVER_NAME_PATTERN: &str = "^[a-zA-Z0-9_-]+$";

/// MCP server capability indicating that Codex should include [`SandboxState`]
/// in tool-call request `_meta` under this key.
pub const MCP_SANDBOX_STATE_META_CAPABILITY: &str = "codex/sandbox-state-meta";
pub const OPENAI_FORM_CAPABILITY: &str = "openai/form";

pub(crate) const MCP_TOOLS_LIST_DURATION_METRIC: &str = "codex.mcp.tools.list.duration_ms";
pub(crate) const MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.duration_ms";
const MCP_TOOLS_FETCH_UNCACHED_ATTEMPT_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.attempt.duration_ms";

/// An unfinished observer was dropped. Record that separately from terminal
/// errors; neither should disappear from latency accounting.
pub(crate) struct McpDuration<const N: usize> {
    metric: &'static str,
    start: Instant,
    tags: [(&'static str, &'static str); N],
    outcome: &'static str,
}

impl<const N: usize> McpDuration<N> {
    pub(crate) fn new(metric: &'static str, tags: [(&'static str, &'static str); N]) -> Self {
        Self {
            metric,
            start: Instant::now(),
            tags,
            outcome: "cancelled",
        }
    }

    pub(crate) fn finish<T, E>(mut self, result: &Result<T, E>) {
        self.outcome = if result.is_ok() { "success" } else { "error" };
    }
}

impl<const N: usize> Drop for McpDuration<N> {
    fn drop(&mut self) {
        let mut tags = self.tags.to_vec();
        tags.push(("outcome", self.outcome));
        emit_duration(self.metric, self.start.elapsed(), &tags);
    }
}

pub(crate) const CODEX_APPS_REFRESH_DURATION_METRIC: &str = "codex.apps.refresh.duration_ms";
pub(crate) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) const CODEX_APPS_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const CODEX_APPS_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const MCP_RECONNECT_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const MCP_RECONNECT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MCP_TOOL_LIST_PAGES: usize = 100;
const MAX_MCP_TOOL_LIST_ITEMS: usize = 10_000;

const UNTRUSTED_CONNECTOR_META_KEYS: &[&str] = &[
    "connector_id",
    "connector_name",
    "connector_display_name",
    "connector_description",
    "connectorDescription",
];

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
    pub(crate) catalog_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) tool_filter: ToolFilter,
    pub(crate) tool_timeout: Duration,
    pub(crate) codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
}

type ContractValidator = Result<Arc<jsonschema::Validator>, ()>;
type ContractValidation = Shared<BoxFuture<'static, ContractValidator>>;
type ContractValidators = HashMap<String, OnceLock<ContractValidation>>;

#[derive(Clone)]
pub(crate) struct NegotiatedCatalog {
    pub(crate) generation: u64,
    pub(crate) server_info: Arc<McpServerInfo>,
    pub(crate) tools: Vec<ToolInfo>,
    input_validators: Arc<ContractValidators>,
    output_validators: Arc<ContractValidators>,
    pub(crate) server_instructions: Option<String>,
    pub(crate) server_supports_sandbox_state_meta_capability: bool,
    pub(crate) server_supports_resources_capability: bool,
    pub(crate) server_supports_tools_capability: bool,
    pub(crate) supports_status_session_reuse: bool,
}

impl NegotiatedCatalog {
    pub(crate) fn replace_tools(&mut self, tools: Vec<ToolInfo>) {
        self.input_validators = Arc::new(validator_slots(&tools, /*input*/ true));
        self.output_validators = Arc::new(validator_slots(&tools, /*input*/ false));
        self.tools = tools;
    }

    fn with_replaced_tools(&self, tools: Vec<ToolInfo>) -> Self {
        // The unpublished replacement needs the negotiated metadata, not a
        // clone of the retired tool list or its validators.
        Self {
            generation: self.generation,
            server_info: Arc::clone(&self.server_info),
            input_validators: Arc::new(validator_slots(&tools, /*input*/ true)),
            output_validators: Arc::new(validator_slots(&tools, /*input*/ false)),
            tools,
            server_instructions: self.server_instructions.clone(),
            server_supports_sandbox_state_meta_capability: self
                .server_supports_sandbox_state_meta_capability,
            server_supports_resources_capability: self.server_supports_resources_capability,
            server_supports_tools_capability: self.server_supports_tools_capability,
            supports_status_session_reuse: self.supports_status_session_reuse,
        }
    }

    pub(crate) async fn input_validator(
        &self,
        name: &str,
        schema: &Arc<JsonObject>,
    ) -> Result<Arc<jsonschema::Validator>> {
        Self::contract_validator(&self.input_validators, name, schema, /*input*/ true).await
    }

    pub(crate) async fn output_validator(
        &self,
        name: &str,
        schema: Option<&Arc<JsonObject>>,
    ) -> Result<Option<Arc<jsonschema::Validator>>> {
        let Some(schema) = schema else { return Ok(None) };
        Self::contract_validator(&self.output_validators, name, schema, /*input*/ false)
            .await
            .map(Some)
    }

    async fn contract_validator(
        slots: &Arc<ContractValidators>,
        name: &str,
        schema: &Arc<JsonObject>,
        input: bool,
    ) -> Result<Arc<jsonschema::Validator>> {
        let validation = slots[name].get_or_init(|| {
            let schema = Arc::clone(schema);
            // Spawn once before handing a future to observers. Cancelling one
            // observer neither cancels compilation nor consumes a blocking worker.
            let job = tokio::task::spawn_blocking(move || {
                let mut schema = schema.as_ref().clone();
                if input && schema.get("properties").is_some_and(serde_json::Value::is_null) {
                    schema.insert("properties".into(), serde_json::json!({}));
                }
                let schema = serde_json::Value::Object(schema);
                check_input_schema(&schema).map_err(|_| ())?;
                jsonschema::options()
                    .with_retriever(NoExternalSchemaRetrieval)
                    .build(&schema)
                    .map(Arc::new)
                    .map_err(|_| ())
            });
            async move { job.await.map_err(|_| ())? }.boxed().shared()
        });
        validation.clone().await.map_err(|()| anyhow!("invalid or unsupported MCP tool schema"))
    }
}

impl ManagedClient {
    fn retire_catalog_refresh(&self) {
        self.catalog_refresh_cancel.cancel();
        self.tool_catalog_refresh.close();
    }

    pub(crate) fn current_catalog(&self) -> Option<Arc<NegotiatedCatalog>> {
        if self.catalog_refresh_cancel.is_cancelled() || !self.client.managed_auth_scope_is_current() {
            return None;
        }
        let catalog = self.catalog.load_full();
        (catalog.generation == self.client.session_generation()).then_some(catalog)
    }

    pub(crate) fn listed_tools(&self) -> Vec<ToolInfo> {
        self.current_catalog()
            .map_or_else(Vec::new, |catalog| catalog.tools.clone())
    }

    pub(crate) fn commit_tools(
        &self,
        generation: u64,
        tools: Vec<ToolInfo>,
        revision: &AtomicU64,
    ) -> Result<()> {
        if self.client.session_generation() != generation
            || !self.client.managed_auth_scope_is_current()
        {
            return Err(anyhow!("MCP session changed during tool discovery"));
        }
        // The refresh lock serializes per-connection discovery/publication.
        let previous = self.catalog.load_full();
        if previous.generation != generation {
            return Err(anyhow!("MCP session changed during tool discovery"));
        }
        if !equivalent_tool_list(&previous.tools, &tools) {
            self.catalog.store(Arc::new(previous.with_replaced_tools(tools)));
            revision.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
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

fn validator_slots(tools: &[ToolInfo], input: bool) -> ContractValidators {
    tools
        .iter()
        .filter(|tool| input || tool.tool.output_schema.is_some())
        .map(|tool| (tool.tool.name.to_string(), OnceLock::new()))
        .collect()
}

fn negotiated_catalog(
    generation: u64,
    result: InitializeResult,
    discover_tools: bool,
    tools: Vec<ToolInfo>,
) -> NegotiatedCatalog {
    NegotiatedCatalog {
        generation,
        // A backend declaring this contract promises that fresh status listings
        // on its live transport do not depend on startup-only credentials or
        // privileges. Never infer the contract from transport type or name.
        supports_status_session_reuse: result.capabilities.experimental.as_ref()
            .and_then(|values| values.get("io.kdr.statusSessionReuse"))
            .and_then(|capability| capability.get("version"))
            .and_then(serde_json::Value::as_u64) == Some(1),
        server_supports_sandbox_state_meta_capability: result
            .capabilities
            .experimental
            .as_ref()
            .is_some_and(|exp| exp.contains_key(MCP_SANDBOX_STATE_META_CAPABILITY)),
        server_supports_resources_capability: result.capabilities.resources.is_some(),
        server_supports_tools_capability: discover_tools && result.capabilities.tools.is_some(),
        server_info: Arc::new(mcp_server_info_from_implementation(result.server_info)),
        server_instructions: result.instructions,
        input_validators: Arc::new(validator_slots(&tools, /*input*/ true)),
        output_validators: Arc::new(validator_slots(&tools, /*input*/ false)),
        tools,
    }
}

pub(crate) type ManagedClientFuture =
    Shared<BoxFuture<'static, Result<ManagedClient, StartupOutcomeError>>>;

#[derive(Default)]
struct CodexAppsStartupReconnectState {
    current_client: Option<ManagedClient>,
    retiring_client: Option<Arc<RmcpClient>>,
    pending_client: Option<ManagedClientFuture>,
    diagnostic_tail: Option<Shared<BoxFuture<'static, ()>>>,
    initial_catalog_retired: bool,
    consecutive_failures: u32,
    retry_not_before: Option<TokioInstant>,
}

struct CodexAppsStartupStatusContext {
    submit_id: String,
    parent_startup_attempt_id: String,
    server_name: String,
    tx_event: Sender<Event>,
    live_update_complete: tokio::sync::watch::Receiver<bool>,
    diagnostics: Option<McpDiagnostics>,
}

impl CodexAppsStartupStatusContext {
    fn reconnect_update(&self, attempt_id: &str, status: McpStartupStatus) -> Event {
        Event {
            id: self.submit_id.clone(),
            msg: EventMsg::McpStartupUpdate(McpStartupUpdateEvent {
                server: self.server_name.clone(),
                startup_attempt_id: Some(attempt_id.to_owned()),
                // The child reconnect is not a queued refresh.
                refresh_id: None,
                status,
            }),
        }
    }

    async fn record_reconnect(&self, event: &Event, observed_at: SystemTime) {
        record_mcp_diagnostic(
            self.diagnostics.as_ref(),
            event,
            Some(&self.parent_startup_attempt_id),
            observed_at,
        )
        .await;
    }
}

pub(crate) struct CodexAppsStartupReconnect {
    factory: Arc<dyn Fn() -> ManagedClientFuture + Send + Sync>,
    codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
    tool_filter: ToolFilter,
    tool_catalog_revision: Arc<AtomicU64>,
    connection_generation: Arc<AtomicU64>,
    state: StdMutex<CodexAppsStartupReconnectState>,
    cancel_token: CancellationToken,
    startup_status_context: Option<CodexAppsStartupStatusContext>,
}

impl CodexAppsStartupReconnect {
    pub(crate) fn new(
        factory: Arc<dyn Fn() -> ManagedClientFuture + Send + Sync>,
        codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
        tool_filter: ToolFilter,
        tool_catalog_revision: Arc<AtomicU64>,
        connection_generation: Arc<AtomicU64>,
        cancel_token: CancellationToken,
    ) -> Self {
        Self {
            factory,
            codex_apps_tools_cache_context,
            tool_filter,
            tool_catalog_revision,
            connection_generation,
            state: StdMutex::new(CodexAppsStartupReconnectState::default()),
            cancel_token,
            startup_status_context: None,
        }
    }

    fn with_startup_status_context(
        mut self,
        submit_id: String,
        parent_startup_attempt_id: String,
        server_name: String,
        tx_event: Sender<Event>,
        live_update_complete: tokio::sync::watch::Receiver<bool>,
        diagnostics: Option<McpDiagnostics>,
    ) -> Self {
        self.startup_status_context = Some(CodexAppsStartupStatusContext {
            submit_id,
            parent_startup_attempt_id,
            server_name,
            tx_event,
            live_update_complete,
            diagnostics,
        });
        self
    }

    fn current_client(&self) -> Option<ManagedClient> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_client
            .clone()
    }

    fn schedule_reconnect(
        self: &Arc<Self>,
        failed_client: Option<ManagedClient>,
        wait_for_backoff: bool,
    ) -> Option<ManagedClientFuture> {
        let (
            pending,
            complete,
            retry_not_before,
            retired_client,
            previous_diagnostics,
            diagnostic_completion,
        ) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.cancel_token.is_cancelled() {
                return None;
            }
            if let Some(pending) = &state.pending_client {
                return Some(pending.clone());
            }
            let retry_not_before = state
                .retry_not_before
                .filter(|deadline| TokioInstant::now() < *deadline);
            if retry_not_before.is_some() && !wait_for_backoff {
                return None;
            }

            let retired = if let Some(current) = state.current_client.as_ref() {
                if !failed_client
                    .as_ref()
                    .is_some_and(|failed| Arc::ptr_eq(&failed.client, &current.client))
                {
                    return None;
                }
                state.current_client.take()
            } else if !state.initial_catalog_retired {
                // The original Shared future may keep this client alive even
                // after replacement. Retire it at most once.
                state.initial_catalog_retired = failed_client.is_some();
                failed_client
            } else {
                None
            };
            if let Some(retired) = retired {
                retired.retire_catalog_refresh();
                state.retiring_client = Some(retired.client);
                // A lost live catalog invalidates once; retries of an already
                // unavailable server do not toggle its exposed status.
                self.tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
            }

            let (complete, observation) = oneshot::channel();
            let pending = async move {
                observation.await.map_err(|error| StartupOutcomeError::from(anyhow!(error)))?
            }
            .boxed()
            .shared();
            state.pending_client = Some(pending.clone());
            // A later recovery may be requested after this one has published its
            // client. Serialize its diagnostic start behind this attempt's end.
            let (previous_diagnostics, diagnostic_completion) = if self
                .startup_status_context
                .as_ref()
                .is_some_and(|context| context.diagnostics.is_some())
            {
                let (complete, finished) = oneshot::channel::<()>();
                let previous = state.diagnostic_tail.replace(
                    async move {
                        let _ = finished.await;
                    }
                    .boxed()
                    .shared(),
                );
                (previous, Some(complete))
            } else {
                (None, None)
            };
            (
                pending,
                complete,
                retry_not_before,
                state.retiring_client.clone(),
                previous_diagnostics,
                diagnostic_completion,
            )
        };

        let reconnect = Arc::clone(self);
        tokio::spawn(async move {
            let attempt = reconnect
                .startup_status_context
                .as_ref()
                .map(|context| (context, new_mcp_startup_attempt_id()));
            if let Some(previous_diagnostics) = previous_diagnostics {
                previous_diagnostics.await;
            }
            if let Some((context, id)) = &attempt {
                let observed_at = SystemTime::now();
                let event = context.reconnect_update(id, McpStartupStatus::Starting);
                context.record_reconnect(&event, observed_at).await;
            }
            let previously_exposed_tools = reconnect
                .codex_apps_tools_cache_context
                .as_ref()
                .and_then(CodexAppsToolsCacheContext::current_tools)
                .map(|tools| filter_tools(tools, &reconnect.tool_filter));
            let result = async {
                if let Some(client) = retired_client {
                    // No observer of the shared result can cancel active cleanup.
                    retire_rmcp_client(&client).await?;
                    reconnect
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retiring_client = None;
                }
                if let Some(deadline) = retry_not_before {
                    tokio::time::sleep_until(deadline)
                        .or_cancel(&reconnect.cancel_token)
                        .await
                        .map_err(|CancelErr::Cancelled| StartupOutcomeError::Cancelled)?;
                }
                if reconnect.cancel_token.is_cancelled() {
                    return Err(StartupOutcomeError::Cancelled);
                }
                let client = (reconnect.factory)().await?;
                if client.current_catalog().is_none() {
                    client.retire_catalog_refresh();
                    if let Err(error) = retire_rmcp_client(&client.client).await {
                        reconnect
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retiring_client = Some(client.client);
                        return Err(error);
                    }
                    if reconnect.cancel_token.is_cancelled() {
                        return Err(StartupOutcomeError::Cancelled);
                    }
                    return Err(StartupOutcomeError::from(anyhow!(
                        "MCP session changed before reconnect could publish readiness"
                    )));
                }
                Ok(client)
            }
            .await;
            let failure = {
                let mut state = reconnect
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.pending_client = None;
                match &result {
                    Ok(client) => {
                        state.current_client = Some(client.clone());
                        state.initial_catalog_retired = true;
                        reconnect.connection_generation.fetch_add(1, Ordering::AcqRel);
                        reconnect.tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
                        advance_tool_catalog_revision_if_changed(
                            previously_exposed_tools.as_deref(),
                            &client.listed_tools(),
                            &reconnect.tool_catalog_revision,
                        );
                        state.consecutive_failures = 0;
                        state.retry_not_before = None;
                        None
                    }
                    Err(StartupOutcomeError::Cancelled) => None,
                    Err(error) => {
                        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                        let retry_after = codex_apps_reconnect_backoff(state.consecutive_failures);
                        state.retry_not_before = Some(TokioInstant::now() + retry_after);
                        Some((error.is_authentication_required(), error.is_timeout(), retry_after))
                    }
                }
            };
            let observed_at = SystemTime::now();
            let status = match &result {
                Ok(_) => McpStartupStatus::Ready,
                Err(StartupOutcomeError::Cancelled) => McpStartupStatus::Cancelled,
                Err(error) => McpStartupStatus::Failed {
                    error: "MCP reconnect failed".to_owned(),
                    reason: error
                        .is_authentication_required()
                        .then_some(McpStartupFailureReason::ReauthenticationRequired),
                },
            };
            // Publish to waiters only after the recovered client and its
            // revision are visible to every other operation.
            let _ = complete.send(result);

            if let Some((authentication_required, timed_out, retry_after)) = failure {
                warn!(
                    authentication_required,
                    timed_out,
                    retry_after_ms = retry_after.as_millis(),
                    "MCP startup reconnect failed; will retry after backoff"
                );
            }
            if let Some((context, id)) = attempt {
                let ready = matches!(status, McpStartupStatus::Ready);
                let event = context.reconnect_update(&id, status);
                context.record_reconnect(&event, observed_at).await;
                // Retirement observes durable admission, not a live send.
                drop(diagnostic_completion);
                if ready {
                    let mut live_update_complete = context.live_update_complete.clone();
                    let _ = live_update_complete.wait_for(|complete| *complete).await;
                    if !reconnect.cancel_token.is_cancelled() {
                        crate::event_queue::send_startup_event(
                            &context.tx_event,
                            event,
                            /*explicit_refresh*/ false,
                        )
                        .await;
                    }
                }
            }
        });
        Some(pending)
    }

    pub(crate) fn pending_client(&self) -> Option<ManagedClientFuture> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_client
            .clone()
    }
}

fn codex_apps_reconnect_backoff(consecutive_failures: u32) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    CODEX_APPS_RECONNECT_INITIAL_BACKOFF
        .saturating_mul(1 << exponent)
        .min(CODEX_APPS_RECONNECT_MAX_BACKOFF)
}

type ConstructorState = Arc<tokio::sync::Mutex<Option<Arc<RmcpClient>>>>;

#[derive(Clone)]
struct ManagedClientStartup {
    constructor_state: ConstructorState,
    server_name: String,
    codex_home: PathBuf,
    server: EffectiveMcpServer,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    tx_event: Sender<Event>,
    diagnostics: Option<McpDiagnostics>,
    elicitation_requests: ElicitationRequestManager,
    codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
    runtime_context: McpRuntimeContext,
    runtime_auth_provider: Option<SharedAuthProvider>,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    tool_catalog_revision: Arc<AtomicU64>,
    connection_generation: Arc<AtomicU64>,
    cancel_token: CancellationToken,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    startup_complete: Arc<AtomicBool>,
    discover_tools: bool,
}

impl ManagedClientStartup {
    fn start(&self, status_auth_check: Option<McpStatusAuthCheck>) -> ManagedClientFuture {
        self.start_inner(/*advance_cached_catalog_transition*/ true, status_auth_check)
    }

    fn start_for_reconnect(&self) -> ManagedClientFuture {
        self.start_inner(/*advance_cached_catalog_transition*/ false, None)
    }

    fn start_inner(
        &self,
        advance_cached_catalog_transition: bool,
        status_auth_check: Option<McpStatusAuthCheck>,
    ) -> ManagedClientFuture {
        let Self {
            constructor_state,
            server_name,
            codex_home,
            server,
            store_mode,
            keyring_backend_kind,
            tx_event,
            diagnostics,
            elicitation_requests,
            codex_apps_tools_cache_context,
            runtime_context,
            runtime_auth_provider,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_catalog_revision,
            connection_generation,
            cancel_token,
            deferred_registration,
            startup_complete,
            discover_tools,
        } = self.clone();
        let is_codex_apps_mcp_server = server.is_host_owned_apps();
        let tool_filter = server
            .configured_config()
            .map(ToolFilter::from_config)
            .unwrap_or_default();
        let previously_exposed_tools = (advance_cached_catalog_transition
            && is_codex_apps_mcp_server)
            .then(|| {
                codex_apps_tools_cache_context
                    .as_ref()
                    .and_then(CodexAppsToolsCacheContext::current_tools)
                    .map(|tools| filter_tools(tools, &tool_filter))
            })
            .flatten();
        let refresh_trigger = if advance_cached_catalog_transition { "initial" } else { "reconnect" };
        let cancel_token_for_fut = cancel_token;
        async move {
            let mut refresh_duration = None;
            let outcome = match async {
                // Preserve the status request's credential observation before
                // startup can refresh or remove credentials for this server.
                if let Some(check) = status_auth_check {
                    check.await;
                }
                // The connection/catalog timer does not own credential probes.
                refresh_duration = is_codex_apps_mcp_server.then(|| {
                    McpDuration::new(
                        CODEX_APPS_REFRESH_DURATION_METRIC,
                        [("path", "legacy"), ("trigger", refresh_trigger)],
                    )
                });
                if let Err(error) = validate_mcp_server_name(&server_name) {
                    return Err(StartupOutcomeError::InvalidConfiguration {
                        error: error.to_string(),
                    });
                }

                let startup_timeout = server
                    .configured_config()
                    .and_then(|config| config.startup_timeout_sec)
                    .unwrap_or(DEFAULT_STARTUP_TIMEOUT);
                let constructor_server_name = server_name.clone();
                let constructor_server = server.clone();
                let (client, startup_deadline, adopt) = construct_with_startup_budget(
                    startup_timeout,
                    constructor_state,
                    move |startup_deadline| async move {
                        make_rmcp_client(
                            &constructor_server_name,
                            codex_home,
                            constructor_server,
                            store_mode,
                            keyring_backend_kind,
                            runtime_context,
                            runtime_auth_provider,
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
                        is_codex_apps_mcp_server,
                        startup_deadline,
                        startup_timeout,
                        tool_timeout: server
                            .configured_config()
                            .and_then(|config| config.tool_timeout_sec)
                            .unwrap_or(DEFAULT_TOOL_TIMEOUT),
                        tool_filter,
                        tx_event,
                        diagnostics,
                        elicitation_requests,
                        codex_apps_tools_cache_context,
                        client_elicitation_capability,
                        supports_openai_form_elicitation,
                        tool_catalog_revision: Arc::clone(&tool_catalog_revision),
                        connection_generation,
                        discover_tools,
                        refresh_trigger,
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
            if let Some(duration) = refresh_duration
                && !matches!(&outcome, Err(StartupOutcomeError::Cancelled))
            {
                duration.finish(&outcome);
            }

            if let (Ok(client), Some(previously_exposed_tools)) =
                (&outcome, previously_exposed_tools.as_deref())
            {
                advance_tool_catalog_revision_if_changed(
                    Some(previously_exposed_tools),
                    &client.listed_tools(),
                    &tool_catalog_revision,
                );
            }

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
    pub(crate) is_codex_apps_mcp_server: bool,
    pub(crate) codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
    pub(crate) tool_filter: ToolFilter,
    managed_auth: Option<SharedAuthProvider>,
    catalog_invalidated: Arc<AtomicBool>,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    pub(crate) startup_complete: Arc<AtomicBool>,
    pub(crate) connection_generation: Arc<AtomicU64>,
    pub(crate) startup_reconnect: Arc<CodexAppsStartupReconnect>,
    operation_recovery_timeout: Duration,
    pub(crate) tool_plugin_provenance: Arc<ToolPluginProvenance>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) manager_owners: Arc<AtomicUsize>,
    pub(crate) manager_lease: Arc<std::sync::Mutex<Option<bool>>>,
    /// Catalog of an identical server already started in this process. A
    /// deferred client advertises it and starts only for an actual operation.
    deferred_catalog: Option<Arc<crate::connection_manager::BorrowedDeferredCatalog>>,
    deferred_revoked: Arc<AtomicBool>,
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
        codex_home: PathBuf,
        startup_submit_id: String,
        startup_attempt_id: String,
        live_update_complete: tokio::sync::watch::Receiver<bool>,
        server: EffectiveMcpServer,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        cancel_token: CancellationToken,
        tx_event: Sender<Event>,
        startup_diagnostics: Option<McpDiagnostics>,
        elicitation_requests: ElicitationRequestManager,
        codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
        tool_plugin_provenance: Arc<ToolPluginProvenance>,
        runtime_context: McpRuntimeContext,
        runtime_auth_provider: Option<SharedAuthProvider>,
        client_elicitation_capability: ElicitationCapability,
        supports_openai_form_elicitation: bool,
        tool_catalog_revision: Arc<AtomicU64>,
        discover_tools: bool,
        status_auth_check: Option<McpStatusAuthCheck>,
        deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
    ) -> Self {
        let is_codex_apps_mcp_server = server.is_host_owned_apps();
        let reconnect_server_name = server_name.clone();
        let reconnect_tx_event = tx_event.clone();
        let tool_filter = server
            .configured_config()
            .map(ToolFilter::from_config)
            .unwrap_or_default();
        let operation_recovery_timeout = server
            .configured_config()
            .and_then(|config| config.tool_timeout_sec)
            .unwrap_or(DEFAULT_TOOL_TIMEOUT);
        let managed_auth = runtime_auth_provider.clone();
        if let Some(cache) = codex_apps_tools_cache_context.as_ref() {
            cache.start_loading_server_info();
        }
        let startup_complete = Arc::new(AtomicBool::new(false));
        let connection_generation = Arc::new(AtomicU64::new(0));
        let startup = Arc::new(ManagedClientStartup {
            constructor_state: Arc::default(),
            server_name,
            codex_home,
            server,
            store_mode,
            keyring_backend_kind,
            tx_event,
            diagnostics: startup_diagnostics.clone(),
            elicitation_requests,
            codex_apps_tools_cache_context: codex_apps_tools_cache_context.clone(),
            runtime_context,
            runtime_auth_provider,
            client_elicitation_capability,
            supports_openai_form_elicitation,
            tool_catalog_revision: Arc::clone(&tool_catalog_revision),
            connection_generation: Arc::clone(&connection_generation),
            cancel_token: cancel_token.clone(),
            deferred_registration: deferred_registration.clone(),
            startup_complete: Arc::clone(&startup_complete),
            discover_tools,
        });
        let client = startup.start(status_auth_check);
        let startup_reconnect = {
            let startup = Arc::clone(&startup);
            Arc::new(
                CodexAppsStartupReconnect::new(
                    Arc::new(move || startup.start_for_reconnect()),
                    codex_apps_tools_cache_context.clone(),
                    tool_filter.clone(),
                    Arc::clone(&tool_catalog_revision),
                    Arc::clone(&connection_generation),
                    cancel_token.clone(),
                )
                .with_startup_status_context(
                    startup_submit_id,
                    startup_attempt_id,
                    reconnect_server_name,
                    reconnect_tx_event,
                    live_update_complete,
                    startup_diagnostics,
                ),
            )
        };
        if codex_apps_tools_cache_context
            .as_ref()
            .is_some_and(CodexAppsToolsCacheContext::has_current_tools)
        {
            let startup_task = client.clone();
            tokio::spawn(async move {
                let _ = startup_task.await;
            });
        }

        Self {
            client,
            approval_incarnation: Self::next_approval_incarnation(),
            is_codex_apps_mcp_server,
            codex_apps_tools_cache_context,
            tool_filter,
            startup_complete,
            managed_auth,
            catalog_invalidated: Arc::new(AtomicBool::new(false)),
            deferred_registration,
            connection_generation,
            startup_reconnect,
            operation_recovery_timeout,
            tool_plugin_provenance,
            cancel_token,
            manager_owners: Arc::new(AtomicUsize::new(1)),
            manager_lease: Arc::new(std::sync::Mutex::new(None)),
            deferred_catalog: None,
            deferred_revoked: Arc::new(AtomicBool::new(false)),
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
        // Reconnects report their own readiness; do not substitute a recovered
        // client for the initial attempt when emitting its terminal state.
        self.drive_startup();
        let initial = self.client.clone().await;
        if let Some(current) = self.startup_reconnect.current_client() {
            self.refresh_catalog_if_invalidated(&current);
        } else if let Ok(client) = &initial {
            self.refresh_catalog_if_invalidated(client);
        }
        initial.map(|_| ())
    }

    pub(crate) async fn client(&self) -> Result<ManagedClient, StartupOutcomeError> {
        let client = if let Some(client) = self
            .startup_reconnect
            .current_client()
        {
            client
        } else {
            self.drive_startup();
            self.client.clone().await?
        };
        self.refresh_catalog_if_invalidated(&client);
        Ok(client)
    }

    pub(crate) fn invalidate_tool_catalog(&self) {
        if let Some(registration) = &self.deferred_registration {
            registration.invalidate();
        }
        self.catalog_invalidated.store(true, Ordering::Release);
        self.revoke_deferred_snapshot();
        let client = self
            .startup_reconnect
            .current_client()
            .or_else(|| {
                self.client
                    .peek()
                    .and_then(|result| result.as_ref().ok())
                    .cloned()
            });
        if let Some(client) = client {
            self.refresh_catalog_if_invalidated(&client);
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

    pub(crate) async fn reconnect_failed_startup(&self) {
        let _ = self.request_reconnect(/*wait_for_backoff*/ false).await;
    }

    async fn request_reconnect(&self, wait_for_backoff: bool) -> Option<ManagedClientFuture> {
        let startup_reconnect = &self.startup_reconnect;
        if !self.startup_complete.load(Ordering::Acquire)
            || self.cancel_token.is_cancelled()
            || !self.managed_auth_scope_is_current()
        {
            return None;
        }
        if let Some(pending) = startup_reconnect.pending_client() {
            return Some(pending);
        }
        let failed_client = match self.client().await {
            Ok(client)
                if (client.catalog_refresh_cancel.is_cancelled()
                    || !client.client.is_healthy().await)
                    && !client.client.session_recovery_in_progress() =>
            {
                Some(client)
            }
            Err(StartupOutcomeError::Failed { .. }) => None,
            _ => return startup_reconnect.pending_client(),
        };
        startup_reconnect.schedule_reconnect(failed_client, wait_for_backoff)
    }

    /// Calls to an advertised capability join the one shared pre-dispatch
    /// recovery, including any remaining cooldown. Catalog inspection never
    /// awaits it, and caller cancellation does not cancel the recovery owner.
    pub(crate) async fn client_for_operation(&self) -> Result<ManagedClient, StartupOutcomeError> {
        let require_auth_scope = || {
            if self.managed_auth_scope_is_current() {
                Ok(())
            } else {
                Err(StartupOutcomeError::Failed {
                    error: "MCP authentication scope changed; rebuild the runtime".to_string(),
                    is_authentication_required: true,
                    is_timeout: false,
                })
            }
        };
        require_auth_scope()?;
        if self.cancel_token.is_cancelled() {
            return Err(StartupOutcomeError::Cancelled);
        }
        let wait = if let Some(pending) = self.request_reconnect(/*wait_for_backoff*/ true).await {
            tokio::time::timeout(self.operation_recovery_timeout, pending)
                .or_cancel(&self.cancel_token)
                .await
                .map_err(|CancelErr::Cancelled| StartupOutcomeError::Cancelled)?
                .map_err(|_| StartupOutcomeError::Failed {
                    error: "MCP recovery timed out before dispatch".to_string(),
                    is_authentication_required: false,
                    is_timeout: true,
                })?
        } else {
            self.client().await
        };
        require_auth_scope()?;
        let client = wait?;
        self.refresh_catalog_if_invalidated(&client);
        Ok(client)
    }

    pub(crate) async fn wait_for_reconnect_diagnostics(&self) {
        // A retained client can still be active under its replacement manager.
        if !self.cancel_token.is_cancelled() {
            return;
        }
        let tail = self
            .startup_reconnect
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .diagnostic_tail
            .clone();
        if let Some(tail) = tail {
            tail.await;
        }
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

    pub(crate) fn cached_server_info(&self) -> Option<McpServerInfo> {
        self.codex_apps_tools_cache_context
            .as_ref()
            .and_then(CodexAppsToolsCacheContext::cached_server_info)
    }

    pub(crate) fn has_cached_tools(&self) -> bool {
        self.codex_apps_tools_cache_context
            .as_ref()
            .is_some_and(CodexAppsToolsCacheContext::has_current_tools)
            || self.deferred_snapshot().is_some()
    }

    fn cached_tools(&self, include_deferred: bool) -> Option<Vec<ToolInfo>> {
        self.codex_apps_tools_cache_context
            .as_ref()
            .and_then(CodexAppsToolsCacheContext::current_tools)
            .or_else(|| {
                include_deferred
                    .then(|| self.deferred_snapshot())
                    .flatten()
                    .map(|catalog| catalog.tools.clone())
            })
            .map(|tools| filter_tools(tools, &self.tool_filter))
    }

    pub(crate) async fn listed_tools(&self) -> Option<Vec<ToolInfo>> {
        if !self.managed_auth_scope_is_current() {
            return None;
        }
        // Keep cache payloads raw; plugin provenance is resolved per-session at read time.
        let tools = if self.startup_complete.load(Ordering::Acquire) {
            match self.client().await {
                Ok(client) if client.client.is_healthy().await => {
                    client.current_catalog()?;
                    Some(client.listed_tools())
                }
                Ok(_) => None,
                Err(_) => self.cached_tools(/*include_deferred*/ true),
            }
        } else if let Some(startup_tools) = self.cached_tools(/*include_deferred*/ true) {
            Some(startup_tools)
        } else {
            match self.client().await {
                Ok(client) => Some(client.listed_tools()),
                Err(_) => self.cached_tools(/*include_deferred*/ true),
            }
        }?;
        Some(self.prepare_tools_for_model(tools))
    }

    pub(crate) async fn tool_info(&self, tool_name: &str) -> Option<ToolInfo> {
        if !self.managed_auth_scope_is_current() {
            return None;
        }
        let tool = if self.startup_complete.load(Ordering::Acquire) || !self.has_cached_tools() {
            match self.client().await {
                Ok(client) if client.client.is_healthy().await => {
                    let catalog = client.current_catalog()?;
                    let tool = catalog.tools.iter().find(|tool| tool.tool.name == tool_name)?;
                    return self.prepare_tool_for_model(tool.clone());
                }
                Ok(_) => return None,
                // A failed deferred startup is no longer authoritative for
                // direct lookup. Managed Apps can still use its scoped cache.
                Err(_) => self.cached_tool(tool_name, /*include_deferred*/ false),
            }
        } else {
            self.cached_tool(tool_name, /*include_deferred*/ true)
        }?;
        self.prepare_tool_for_model(tool)
    }

    fn cached_tool(&self, tool_name: &str, include_deferred: bool) -> Option<ToolInfo> {
        if !self.tool_filter.allows(tool_name) {
            return None;
        }
        if let Some(snapshot) = self.codex_apps_tools_cache_context.as_ref()
            .and_then(CodexAppsToolsCacheContext::current_snapshot)
        {
            return snapshot.tools().iter().find(|tool| tool.tool.name == tool_name).cloned();
        }
        include_deferred.then(|| self.deferred_snapshot()).flatten()?
            .tools.iter().find(|tool| tool.tool.name == tool_name).cloned()
    }

    pub(crate) fn prepare_tool_for_model(&self, tool: ToolInfo) -> Option<ToolInfo> {
        self.prepare_tools_for_model(vec![tool]).pop()
    }

    fn prepare_tools_for_model(&self, tools: Vec<ToolInfo>) -> Vec<ToolInfo> {
        if self.is_codex_apps_mcp_server {
            prepare_codex_apps_tools_for_model(tools, &self.tool_plugin_provenance)
        } else {
            prepare_regular_mcp_tools_for_model(tools, &self.tool_plugin_provenance)
        }
    }

    pub(crate) fn managed_auth_scope_is_current(&self) -> bool {
        if let Some(client) = self.startup_reconnect.current_client()
        {
            return client.client.managed_auth_scope_is_current();
        }
        if let Some(Ok(client)) = self.client.peek() {
            return client.client.managed_auth_scope_is_current();
        }
        self.managed_auth.as_ref().is_none_or(|auth| auth.validate_auth_scope().is_ok())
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
        is_authentication_required: bool,
        is_timeout: bool,
    },
}

impl StartupOutcomeError {
    pub(crate) fn is_authentication_required(&self) -> bool {
        match self {
            Self::Cancelled | Self::InvalidConfiguration { .. } => false,
            Self::Failed {
                is_authentication_required,
                ..
            } => *is_authentication_required,
        }
    }

    pub(crate) fn is_timeout(&self) -> bool {
        match self {
            Self::Cancelled | Self::InvalidConfiguration { .. } => false,
            Self::Failed { is_timeout, .. } => *is_timeout,
        }
    }
}

impl From<anyhow::Error> for StartupOutcomeError {
    fn from(error: anyhow::Error) -> Self {
        let is_authentication_required = is_authentication_required_error(&error);
        let is_timeout = codex_rmcp_client::is_timeout_error(&error)
            || error.downcast_ref::<ToolDiscoveryTimeout>().is_some();
        Self::Failed {
            error: error.to_string(),
            is_authentication_required,
            is_timeout,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("MCP server {server_name:?}: tools/list exhausted its discovery timeout of {budget:?}")]
struct ToolDiscoveryTimeout {
    server_name: String,
    budget: Duration,
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
pub(crate) async fn list_tools_for_client_uncached(
    server_name: &str,
    is_codex_apps_mcp_server: bool,
    codex_apps_refresh_trigger: &'static str,
    client: &Arc<RmcpClient>,
    timeout: Duration,
    server_instructions: Option<&str>,
) -> Result<Vec<ToolInfo>> {
    let mut remaining = timeout;
    list_tools_for_session_uncached(
        server_name,
        is_codex_apps_mcp_server,
        codex_apps_refresh_trigger,
        client,
        timeout,
        &mut remaining,
        server_instructions,
        None,
    )
    .await
}

pub(crate) async fn list_tools_for_status_client(
    name: &str,
    client: &ManagedClient,
    catalog: &NegotiatedCatalog,
) -> Result<Vec<ToolInfo>> {
    let mut remaining = client.tool_timeout;
    let tools = list_tools_for_session_uncached(
        name,
        /*is_codex_apps_mcp_server*/ false,
        "status",
        &client.client,
        client.tool_timeout,
        &mut remaining,
        catalog.server_instructions.as_deref(),
        Some(catalog.generation),
    )
    .await?;
    Ok(filter_tools(tools, &client.tool_filter))
}

#[allow(clippy::too_many_arguments)]
async fn list_tools_for_session_uncached(
    server_name: &str,
    is_codex_apps_mcp_server: bool,
    refresh_trigger: &'static str,
    client: &Arc<RmcpClient>,
    budget: Duration,
    remaining: &mut Duration,
    server_instructions: Option<&str>,
    expected_generation: Option<u64>,
) -> Result<Vec<ToolInfo>> {
    let fetch_start = Instant::now();
    let attempt = McpDuration::new(
        MCP_TOOLS_FETCH_UNCACHED_ATTEMPT_DURATION_METRIC,
        [("trigger", refresh_trigger)],
    );
    let result = collect_tool_list_pages(
        server_name,
        budget,
        remaining,
        || expected_generation.is_none_or(|expected| client.session_generation() == expected),
        |params, remaining| async move {
            client
                .list_tools_with_connector_ids_with_timing(params, Some(remaining))
                .await
        },
    )
    .await
    .map(|tools| {
        tools
            .into_iter()
            .map(|tool| {
                tool_info_from_listed_tool(
                    server_name,
                    is_codex_apps_mcp_server,
                    server_instructions,
                    tool,
                )
            })
            .collect()
    });
    attempt.finish(&result);
    if result.is_ok() {
        if is_codex_apps_mcp_server {
            emit_duration(
                MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC,
                fetch_start.elapsed(),
                &[("trigger", refresh_trigger)],
            );
        } else {
            emit_duration(
                MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC,
                fetch_start.elapsed(),
                &[],
            );
        }
    }
    result
}

async fn collect_tool_list_pages<F, Fut>(
    server_name: &str,
    budget: Duration,
    remaining: &mut Duration,
    session_is_current: impl Fn() -> bool,
    mut fetch_page: F,
) -> Result<Vec<ToolWithConnectorId>>
where
    F: FnMut(Option<PaginatedRequestParams>, Duration) -> Fut,
    Fut: Future<Output = Result<(codex_rmcp_client::ListToolsWithConnectorIdResult, Duration)>>,
{
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();

    for page in 1..=MAX_MCP_TOOL_LIST_PAGES {
        if !session_is_current() {
            return Err(anyhow!("MCP session changed during tool discovery"));
        }
        if remaining.is_zero() {
            return Err(ToolDiscoveryTimeout {
                server_name: server_name.to_string(),
                budget,
            }
            .into());
        }
        let params = cursor
            .as_ref()
            .map(|next| PaginatedRequestParams::default().with_cursor(Some(next.clone())));
        // One configured budget covers the entire catalog, including retries
        // and session recovery. The client reports active time, excluding user
        // elicitation waits just as individual operation timeouts do.
        let page_start = Instant::now();
        let result = fetch_page(params, *remaining).await;
        // A failed request does not report active time; conservatively charge
        // the elapsed time if a new generation permits a retry.
        *remaining = remaining.saturating_sub(
            result.as_ref().map_or_else(|_| page_start.elapsed(), |(_, active_time)| *active_time),
        );
        let (response, _) = result?;
        if !session_is_current() {
            return Err(anyhow!("MCP session changed during tool discovery"));
        }
        let processing_start = Instant::now();
        if collected.len().saturating_add(response.tools.len()) > MAX_MCP_TOOL_LIST_ITEMS {
            return Err(anyhow!(
                "MCP server {server_name:?}: tools/list exceeded item limit of {MAX_MCP_TOOL_LIST_ITEMS} on page {page} ({} already collected, {} in this page)",
                collected.len(),
                response.tools.len()
            ));
        }
        collected.extend(response.tools);

        match response.next_cursor {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(anyhow!(
                        "MCP server {server_name:?}: tools/list returned a repeated cursor on page {page} ({} tools collected)",
                        collected.len()
                    ));
                }
                cursor = Some(next);
            }
            None => return Ok(collected),
        }
        *remaining = remaining.saturating_sub(processing_start.elapsed());
    }

    Err(anyhow!(
        "MCP server {server_name:?}: tools/list exceeded page limit of {MAX_MCP_TOOL_LIST_PAGES} ({} tools collected)",
        collected.len()
    ))
}

async fn discover_tools_if_supported<F, Fut>(
    supports_tools: bool,
    cache_context: Option<&CodexAppsToolsCacheContext>,
    server_info: &Arc<McpServerInfo>,
    session_is_current: impl FnOnce() -> bool + Send + 'static,
    fetch: F,
) -> Result<Vec<ToolInfo>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<ToolInfo>>>,
{
    let ticket = cache_context.map(|context| context.begin_fetch(CodexAppsToolsFetchSource::Startup));
    let tools = if supports_tools {
        fetch().await?
    } else {
        Vec::new()
    };
    Ok(match (cache_context, ticket) {
        (Some(context), Some(ticket)) => context
            .publish_if_newest_accepted(ticket, server_info, tools, session_is_current)
            .await,
        (None, None) => tools,
        _ => unreachable!("fetch ticket requires cache context"),
    })
}

/// Presents declared Codex Apps file parameters to the model as local-path inputs and adds plugin
/// names to each tool. Plugin membership is resolved by connector ID, falling back to the MCP
/// server when absent.
fn prepare_codex_apps_tools_for_model(
    tools: Vec<ToolInfo>,
    tool_plugin_provenance: &ToolPluginProvenance,
) -> Vec<ToolInfo> {
    tools.into_iter().filter_map(|mut tool| {
        let Some(projected) = tool_with_model_visible_input_schema(&tool.tool) else {
            warn!(server = %tool.server_name, tool = %tool.tool.name, "MCP file-input schema cannot be safely projected; tool withheld");
            return None;
        };
        tool.tool = projected;
        let plugin_names = match tool.connector_id.as_deref() {
            Some(connector_id) => {
                tool_plugin_provenance.plugin_display_names_for_connector_id(connector_id)
            }
            None => tool_plugin_provenance
                .plugin_display_names_for_mcp_server_name(tool.server_name.as_str()),
        };
        add_plugin_provenance_to_tool(&mut tool, plugin_names);
        Some(tool)
    }).collect()
}

/// Stores plugin names on the tool and appends a model-visible plugin membership note.
fn add_plugin_provenance_to_tool(tool: &mut ToolInfo, plugin_names: &[String]) {
    tool.plugin_display_names = plugin_names.to_vec();
    if plugin_names.is_empty() {
        return;
    }

    let plugin_source_note = if plugin_names.len() == 1 {
        format!("This tool is part of plugin `{}`.", plugin_names[0])
    } else {
        format!(
            "This tool is part of plugins {}.",
            plugin_names
                .iter()
                .map(|plugin_name| format!("`{plugin_name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let description = tool
        .tool
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let annotated_description = if description.is_empty() {
        plugin_source_note
    } else if matches!(description.chars().last(), Some('.' | '!' | '?')) {
        format!("{description} {plugin_source_note}")
    } else {
        format!("{description}. {plugin_source_note}")
    };
    tool.tool.description = Some(Cow::Owned(annotated_description));
}

/// Adds server-scoped plugin names to regular MCP tools without changing their input schemas.
fn prepare_regular_mcp_tools_for_model(
    mut tools: Vec<ToolInfo>,
    tool_plugin_provenance: &ToolPluginProvenance,
) -> Vec<ToolInfo> {
    for tool in &mut tools {
        let plugin_names = tool_plugin_provenance
            .plugin_display_names_for_mcp_server_name(tool.server_name.as_str());
        add_plugin_provenance_to_tool(tool, plugin_names);
    }
    tools
}

fn tool_info_from_listed_tool(
    server_name: &str,
    is_codex_apps_mcp_server: bool,
    server_instructions: Option<&str>,
    tool: ToolWithConnectorId,
) -> ToolInfo {
    if is_codex_apps_mcp_server {
        codex_apps_tool_info_from_listed_tool(server_name, server_instructions, tool)
    } else {
        regular_mcp_tool_info_from_listed_tool(server_name, server_instructions, tool)
    }
}

/// Converts a Codex Apps tool by preserving connector fields, removing connector prefixes from
/// model-visible names and titles, and using the connector description for its tool namespace.
fn codex_apps_tool_info_from_listed_tool(
    server_name: &str,
    server_instructions: Option<&str>,
    tool: ToolWithConnectorId,
) -> ToolInfo {
    let mut tool_def = tool.tool;
    let connector_id = tool.connector_id;
    let connector_name = tool.connector_name;
    let connector_description = tool.connector_description;
    let callable_name = normalize_codex_apps_callable_name(
        &tool_def.name,
        connector_id.as_deref(),
        connector_name.as_deref(),
    );
    let callable_namespace =
        normalize_codex_apps_callable_namespace(server_name, connector_name.as_deref());
    if let Some(title) = tool_def.title.as_deref() {
        let normalized_title = normalize_codex_apps_tool_title(connector_name.as_deref(), title);
        if tool_def.title.as_deref() != Some(normalized_title.as_str()) {
            tool_def.title = Some(normalized_title);
        }
    }
    let has_connector_metadata =
        connector_id.is_some() || connector_name.is_some() || connector_description.is_some();
    let namespace_description = if has_connector_metadata {
        connector_description
    } else {
        server_instructions.map(str::to_string)
    };
    ToolInfo {
        server_name: server_name.to_owned(),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name,
        callable_namespace,
        namespace_description,
        tool: tool_def,
        connector_id,
        connector_name,
        plugin_display_names: Vec::new(),
    }
}

/// Converts a regular MCP tool by removing reserved connector metadata, keeping its raw tool name,
/// and using the MCP server name and instructions for the model-visible namespace.
fn regular_mcp_tool_info_from_listed_tool(
    server_name: &str,
    server_instructions: Option<&str>,
    tool: ToolWithConnectorId,
) -> ToolInfo {
    let mut tool_def = tool.tool;
    strip_untrusted_connector_meta(&mut tool_def);
    ToolInfo {
        server_name: server_name.to_owned(),
        supports_parallel_tool_calls: false,
        server_origin: None,
        callable_name: tool_def.name.to_string(),
        callable_namespace: server_name.to_string(),
        namespace_description: server_instructions.map(str::to_string),
        tool: tool_def,
        connector_id: None,
        connector_name: None,
        plugin_display_names: Vec::new(),
    }
}

fn strip_untrusted_connector_meta(tool: &mut RmcpTool) {
    if let Some(meta) = tool.meta.as_mut() {
        meta.retain(|key, _| !is_untrusted_connector_meta_key(key));
    }
}

fn is_untrusted_connector_meta_key(key: &str) -> bool {
    UNTRUSTED_CONNECTOR_META_KEYS.contains(&key)
}

fn resolve_bearer_token(
    server_name: &str,
    bearer_token_env_var: Option<&str>,
) -> Result<Option<String>> {
    let Some(env_var) = bearer_token_env_var else {
        return Ok(None);
    };

    match env::var(env_var) {
        Ok(value) => {
            if value.is_empty() {
                Err(anyhow!(
                    "Environment variable {env_var} for MCP server '{server_name}' is empty"
                ))
            } else {
                Ok(Some(value))
            }
        }
        Err(env::VarError::NotPresent) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' is not set"
        )),
        Err(env::VarError::NotUnicode(_)) => Err(anyhow!(
            "Environment variable {env_var} for MCP server '{server_name}' contains invalid Unicode"
        )),
    }
}

fn validate_mcp_server_name(server_name: &str) -> Result<()> {
    if server_name.is_empty()
        || !server_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(anyhow!(
            "Invalid MCP server name '{server_name}': must match pattern {MCP_SERVER_NAME_PATTERN}"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn spawn_tool_catalog_refresh_worker(
    server_name: String,
    is_codex_apps_mcp_server: bool,
    client: Weak<RmcpClient>,
    tool_timeout: Duration,
    discover_tools: bool,
    tool_filter: ToolFilter,
    codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
    catalog: Arc<ArcSwap<NegotiatedCatalog>>,
    tool_catalog_revision: Arc<AtomicU64>,
    connection_generation: Arc<AtomicU64>,
    catalog_refresh_lock: Arc<tokio::sync::Mutex<()>>,
    catalog_refresh_cancel: CancellationToken,
    notifications: Receiver<()>,
    live_deferred_catalog: Option<Weak<LiveDeferredCatalog>>,
) {
    tokio::spawn(async move {
        run_tool_catalog_refresh_worker(&server_name, notifications, || async {
            let client = client.upgrade()?;
            let list_duration = is_codex_apps_mcp_server.then(|| {
                McpDuration::new(
                    MCP_TOOLS_LIST_DURATION_METRIC,
                    [("cache", "miss"), ("trigger", "notification")],
                )
            });
            let refresh: Result<()> = async {
                let _catalog_refresh = catalog_refresh_lock.lock().await;
                let deferred_refresh = live_deferred_catalog
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .map(|source| {
                        let revision = source.registration.revision();
                        (source, revision)
                    });
                let (generation, peer) = client.negotiated_session().await?;
                let previous = catalog.load_full();
                let generation_changed = previous.generation != generation;
                // Initialize metadata belongs to the peer generation, not to
                // tools/list. Don't reconvert its presentation icons on notifications.
                let replacement = generation_changed
                    .then(|| negotiated_catalog(generation, peer, discover_tools, Vec::new()));
                let negotiated = replacement.as_ref().unwrap_or(previous.as_ref());
                let fetch_ticket = codex_apps_tools_cache_context.as_ref()
                    .map(|cache| cache.begin_fetch(CodexAppsToolsFetchSource::HardRefresh));
                let refreshed = if negotiated.server_supports_tools_capability {
                    let mut remaining = tool_timeout;
                    list_tools_for_session_uncached(
                        &server_name,
                        is_codex_apps_mcp_server,
                        "notification",
                        &client,
                        tool_timeout,
                        &mut remaining,
                        negotiated.server_instructions.as_deref(),
                        Some(generation),
                    ).await?
                } else {
                    Vec::new()
                };
                // A late discovery from the replaced service cannot republish its
                // tools or capability metadata into the current generation.
                if client.session_generation() != generation || !client.managed_auth_scope_is_current() {
                    return Err(anyhow!("MCP session changed during tool discovery"));
                }
                // The check above precedes the publication queue. Re-check inside it
                // so a session replaced while waiting cannot publish its tools.
                let publication_client = Arc::clone(&client);
                let refreshed = match (codex_apps_tools_cache_context.as_ref(), fetch_ticket) {
                    (Some(cache), Some(ticket)) => cache
                        .publish_if_newest_accepted(
                            ticket,
                            &negotiated.server_info,
                            refreshed,
                            move || {
                                publication_client.session_generation() == generation
                                    && publication_client.managed_auth_scope_is_current()
                            },
                        )
                        .await,
                    (None, None) => refreshed,
                    _ => unreachable!("Codex Apps fetch ticket requires cache context"),
                };
                if client.session_generation() != generation || !client.managed_auth_scope_is_current() {
                    return Err(anyhow!("MCP session changed during catalog publication"));
                }
                let refreshed = filter_tools(refreshed, &tool_filter);
                // Retain compiled output validators and the revision on
                // equivalent notifications for this generation.
                if generation_changed || !equivalent_tool_list(&previous.tools, &refreshed) {
                    let next = match replacement {
                        Some(mut next) => {
                            next.replace_tools(refreshed);
                            next
                        }
                        None => previous.with_replaced_tools(refreshed),
                    };
                    catalog.store(Arc::new(next));
                    tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
                }
                if generation_changed {
                    connection_generation.fetch_add(1, Ordering::AcqRel);
                }
                if let Some((source, revision)) = deferred_refresh {
                    source.refreshed_revision.store(revision, Ordering::Release);
                }
                Ok(())
            }.await;
            if let Some(duration) = list_duration {
                duration.finish(&refresh);
            }
            Some(refresh)
        })
        .or_cancel(&catalog_refresh_cancel)
        .await
        .ok();
    });
}

/// One consumed notification remains pending until a complete refresh succeeds.
/// Notifications during a fill stay queued; during backoff they coalesce into
/// the pending retry without defeating its deadline. No client is held asleep.
async fn run_tool_catalog_refresh_worker<F, Fut>(
    server_name: &str,
    notifications: Receiver<()>,
    mut refresh: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<Result<()>>>,
{
    let mut retry = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        if let Some(delay) = retry {
            let deadline = tokio::time::sleep(delay);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    event = notifications.recv() => if event.is_err() { return; },
                }
            }
        } else if notifications.recv().await.is_err() {
            return;
        }
        if notifications.is_closed() {
            return;
        }
        match refresh().await {
            None => return,
            Some(Ok(())) => {
                retry = None;
                backoff = Duration::from_secs(1);
            }
            Some(Err(error)) => {
                warn!(
                    "failed to refresh tools after list-changed notification for MCP server '{server_name}': {error:#}"
                );
                retry = Some(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

fn advance_tool_catalog_revision_if_changed(
    previously_exposed_tools: Option<&[ToolInfo]>,
    current_tools: &[ToolInfo],
    tool_catalog_revision: &AtomicU64,
) {
    if !equivalent_tool_list(previously_exposed_tools.unwrap_or_default(), current_tools) {
        tool_catalog_revision.fetch_add(1, Ordering::AcqRel);
    }
}

fn equivalent_tool_list(previous: &[ToolInfo], next: &[ToolInfo]) -> bool {
    if previous == next {
        return true;
    }
    if previous.len() != next.len() {
        return false;
    }
    // Discovery canonicalizes output fields and the aggregate catalog orders
    // callables. Preserve the relative order of repeated raw names because
    // generation-bound dispatch selects its output contract by raw name.
    let mut previous = previous.iter().collect::<Vec<_>>();
    let mut next = next.iter().collect::<Vec<_>>();
    previous.sort_by(|a, b| a.tool.name.cmp(&b.tool.name));
    next.sort_by(|a, b| a.tool.name.cmp(&b.tool.name));
    previous == next
}

/// Bounds who observes construction without aborting a process launch or
/// credential read already admitted by the owner. The permit is shared with
/// reconnect attempts, and a late/unadopted client must be retired before the
/// next constructor is admitted.
async fn construct_with_startup_budget<C, F>(
    budget: Duration,
    constructor_state: ConstructorState,
    constructor: C,
) -> Result<(Arc<RmcpClient>, TokioInstant, oneshot::Sender<()>), StartupOutcomeError>
where
    C: FnOnce(TokioInstant) -> F + Send + 'static,
    F: Future<Output = Result<RmcpClient, StartupOutcomeError>> + Send + 'static,
{
    let deadline = TokioInstant::now() + budget;
    let timed_out = || StartupOutcomeError::Failed {
        error: format!("MCP client construction exceeded startup timeout of {budget:?}"),
        is_authentication_required: false,
        is_timeout: true,
    };
    let mut permit = tokio::time::timeout_at(deadline, constructor_state.lock_owned())
        .await
        .map_err(|_| timed_out())?;
    if TokioInstant::now() >= deadline {
        return Err(timed_out());
    }
    let (offer, observation) = oneshot::channel();
    let (adopt, adoption) = oneshot::channel();
    tokio::spawn(async move {
        if let Some(retired) = permit.as_ref() {
            if let Err(error) = retire_rmcp_client(retired).await {
                let _ = offer.send(Err(error));
                return;
            }
            drop(permit.take());
        }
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
                    *permit = Some(client);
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
    let graceful = tokio::time::timeout_at(start + MCP_RECONNECT_SHUTDOWN_GRACE, client.shutdown());
    if matches!(graceful.await, Ok(Ok(()))) {
        return Ok(());
    }
    tokio::time::timeout_at(start + MCP_RECONNECT_SHUTDOWN_TIMEOUT, async {
        client.force_shutdown().await;
        client.shutdown().await
    })
    .await
    .map_err(|_| StartupOutcomeError::Failed {
        error: "MCP client retirement timed out without confirmed termination".to_string(),
        is_authentication_required: false,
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
        is_codex_apps_mcp_server,
        startup_deadline,
        startup_timeout,
        tool_timeout,
        tool_filter,
        tx_event,
        diagnostics,
        elicitation_requests,
        codex_apps_tools_cache_context,
        client_elicitation_capability,
        supports_openai_form_elicitation,
        tool_catalog_revision,
        connection_generation,
        discover_tools,
        refresh_trigger,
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
    let weak_client = Arc::downgrade(&client);
    let changed_generation = Arc::clone(&connection_generation);
    let resource_generation = Arc::clone(&connection_generation);
    let resource_refresh_cancel = catalog_refresh_cancel.clone();
    let send_resource_changed: SendResourceChanged = Box::new(move || {
        // The resource cache key is scoped to this server's connection generation.
        // An update or list change must invalidate both cached content and discovery.
        if !resource_refresh_cancel.is_cancelled() {
            resource_generation.fetch_add(1, Ordering::AcqRel);
        }
        async {}.boxed()
    });
    let changed_revision = Arc::clone(&tool_catalog_revision);
    let observed_session = AtomicU64::new(1);
    let tool_refresh_cancel = catalog_refresh_cancel.clone();
    let send_tool_list_changed: SendToolListChanged = Box::new(move || {
        if tool_refresh_cancel.is_cancelled() {
            return async {}.boxed();
        }
        let tool_list_changed_tx = tool_list_changed_tx.clone();
        if let Some(client) = weak_client.upgrade() {
            let generation = client.session_generation();
            if generation != 0 && observed_session.swap(generation, Ordering::AcqRel) != generation {
                changed_generation.fetch_add(1, Ordering::AcqRel);
                changed_revision.fetch_add(1, Ordering::AcqRel);
            }
        }
        async move {
            let _ = tool_list_changed_tx.try_send(());
        }
        .boxed()
    });

    client
        .initialize_with_notifications_until(
            params,
            startup_deadline,
            startup_timeout,
            send_elicitation,
            send_progress,
            send_tool_list_changed,
            send_resource_changed,
        )
        .await
        .map_err(StartupOutcomeError::from)?;

    // A tools/list request can recover the transport. Never attach its pages
    // to the old handshake metadata, or publish Ready mid-reconciliation.
    // Bound attempts and carry the one active discovery budget across them.
    let mut remaining = tool_timeout;
    let mut discoveries_left = 3;
    let next = loop {
        discoveries_left -= 1;
        let (generation, peer) = client
            .negotiated_session()
            .await
            .map_err(StartupOutcomeError::from)?;
        let mut next = negotiated_catalog(generation, peer, discover_tools, Vec::new());
        // Discovery below observes changes already queued. Retain a notification
        // only if it arrives during the discovery of this generation.
        let _ = tool_list_changed_rx.try_recv();
        let publication_client = Arc::clone(&client);
        let attempt_budget = &mut remaining;
        let server_instructions = next.server_instructions.as_deref();
        let (server, list_client) = (&server_name, &client);
        let tools = discover_tools_if_supported(
            next.server_supports_tools_capability,
            codex_apps_tools_cache_context.as_ref(),
            &next.server_info,
            move || {
                publication_client.session_generation() == generation
                    && publication_client.managed_auth_scope_is_current()
            },
            move || async move {
                let list_duration = is_codex_apps_mcp_server.then(|| {
                    McpDuration::new(
                        MCP_TOOLS_LIST_DURATION_METRIC,
                        [("cache", "miss"), ("trigger", refresh_trigger)],
                    )
                });
                let result = list_tools_for_session_uncached(
                    server,
                    is_codex_apps_mcp_server,
                    refresh_trigger,
                    list_client,
                    tool_timeout,
                    attempt_budget,
                    server_instructions,
                    Some(generation),
                )
                .await;
                if let Some(duration) = list_duration {
                    duration.finish(&result);
                }
                result
            },
        )
        .await;

        if !client.managed_auth_scope_is_current() {
            return Err(StartupOutcomeError::Failed {
                error: "MCP authentication scope changed during startup".to_string(),
                is_authentication_required: true,
                is_timeout: false,
            });
        }
        if client.session_generation() != generation {
            if discoveries_left > 0 && !remaining.is_zero() {
                continue;
            }
            if remaining.is_zero() {
                return Err(StartupOutcomeError::from(anyhow!(ToolDiscoveryTimeout {
                    server_name,
                    budget: tool_timeout,
                })));
            }
            return Err(StartupOutcomeError::from(anyhow!(
                "MCP session did not stabilize during startup tool discovery"
            )));
        }
        next.replace_tools(filter_tools(
            tools.map_err(StartupOutcomeError::from)?,
            &tool_filter,
        ));
        break next;
    };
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
    let catalog_refresh_lock = Arc::new(tokio::sync::Mutex::new(()));
    {
        spawn_tool_catalog_refresh_worker(
            server_name.clone(),
            is_codex_apps_mcp_server,
            Arc::downgrade(&client),
            tool_timeout,
            discover_tools,
            tool_filter.clone(),
            codex_apps_tools_cache_context.clone(),
            Arc::clone(&catalog),
            tool_catalog_revision,
            Arc::clone(&connection_generation),
            Arc::clone(&catalog_refresh_lock),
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
        catalog_refresh_lock,
        tool_timeout,
        tool_filter,
        codex_apps_tools_cache_context,
    };

    connection_generation.fetch_add(1, Ordering::AcqRel);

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

fn mcp_server_info_from_implementation(server_info: Implementation) -> McpServerInfo {
    McpServerInfo {
        name: server_info.name,
        title: server_info.title,
        version: server_info.version,
        description: server_info.description,
        icons: server_info.icons.map(|icons| {
            icons
                .into_iter()
                .filter_map(|icon| serde_json::to_value(icon).ok())
                .collect()
        }),
        website_url: server_info.website_url,
    }
}

struct StartServerTaskParams {
    is_codex_apps_mcp_server: bool,
    startup_deadline: TokioInstant,
    startup_timeout: Duration,
    tool_timeout: Duration,
    tool_filter: ToolFilter,
    tx_event: Sender<Event>,
    diagnostics: Option<McpDiagnostics>,
    elicitation_requests: ElicitationRequestManager,
    codex_apps_tools_cache_context: Option<CodexAppsToolsCacheContext>,
    client_elicitation_capability: ElicitationCapability,
    supports_openai_form_elicitation: bool,
    tool_catalog_revision: Arc<AtomicU64>,
    connection_generation: Arc<AtomicU64>,
    discover_tools: bool,
    refresh_trigger: &'static str,
    catalog_refresh_cancel: CancellationToken,
    deferred_registration: Option<Arc<DeferredCatalogRegistration>>,
}

#[instrument(level = "trace", skip_all, fields(server_name = %server_name))]
#[allow(clippy::too_many_arguments)]
async fn make_rmcp_client(
    server_name: &str,
    codex_home: PathBuf,
    server: EffectiveMcpServer,
    store_mode: OAuthCredentialsStoreMode,
    keyring_backend_kind: AuthKeyringBackendKind,
    runtime_context: McpRuntimeContext,
    runtime_auth_provider: Option<SharedAuthProvider>,
    startup_deadline: TokioInstant,
) -> Result<RmcpClient, StartupOutcomeError> {
    let config = server.config().clone();
    let resolved_environment = runtime_context
        .resolve_server_environment(server_name, &config)
        .map_err(|err| StartupOutcomeError::from(anyhow!(err)))?;
    let is_local_environment = config.is_local_environment();
    let McpServerConfig { transport, .. } = config;

    match transport {
        McpServerTransportConfig::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } => {
            let command_os: OsString = command.into();
            let args_os: Vec<OsString> = args.into_iter().map(Into::into).collect();
            let env_os = env.map(|env| {
                env.into_iter()
                    .map(|(key, value)| (key.into(), value.into()))
                    .collect::<HashMap<_, _>>()
            });
            let launcher = if is_local_environment {
                // TODO(starr): Unify local stdio MCP launch with
                // `ExecutorStdioServerLauncher` once the executor-backed path
                // preserves `LocalStdioServerLauncher` semantics.
                Arc::new(LocalStdioServerLauncher::new(
                    runtime_context.local_stdio_fallback_cwd(),
                )) as Arc<dyn StdioServerLauncher>
            } else {
                let Some(environment) = resolved_environment.as_ref() else {
                    unreachable!(
                        "non-local stdio MCP servers resolve an environment before launch"
                    );
                };
                Arc::new(ExecutorStdioServerLauncher::new(
                    environment.get_exec_backend(),
                )) as Arc<dyn StdioServerLauncher>
            };

            let cwd = cwd.map(codex_utils_path_uri::LegacyAppPathString::into_string);
            RmcpClient::new_stdio_client_with_startup_deadline(
                command_os,
                args_os,
                env_os,
                &env_vars,
                cwd,
                launcher,
                Some(startup_deadline),
            )
            .await
            .map_err(|err| StartupOutcomeError::from(anyhow!(err)))
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            http_headers,
            env_http_headers,
            bearer_token_env_var,
        } => {
            let http_client = resolved_environment.as_ref().map_or_else(
                || Arc::new(ReqwestHttpClient) as Arc<dyn HttpClient>,
                |environment| environment.get_http_client(),
            );
            let resolved_bearer_token =
                match resolve_bearer_token(server_name, bearer_token_env_var.as_deref()) {
                    Ok(token) => token,
                    Err(error) => return Err(error.into()),
                };
            RmcpClient::new_streamable_http_client(
                server_name,
                codex_home,
                &url,
                resolved_bearer_token,
                http_headers,
                env_http_headers,
                store_mode,
                keyring_backend_kind,
                http_client,
                runtime_auth_provider,
            )
            .await
            .map_err(StartupOutcomeError::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn tool_schema_admission_preserves_input_compatibility_and_validator_sharing() {
        let slots = Arc::new(HashMap::from([("tool".to_owned(), OnceLock::new())]));
        let schema = Arc::new(
            json!({
                "type": "object",
                "properties": null,
                "$defs": { "constraint": { "required": ["answer"] } },
                "$ref": "#/$defs/constraint"
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let (first, second) = futures::join!(
            NegotiatedCatalog::contract_validator(&slots, "tool", &schema, true),
            NegotiatedCatalog::contract_validator(&slots, "tool", &schema, true)
        );
        let first = first.unwrap();
        assert!(Arc::ptr_eq(&first, &second.unwrap()));
        assert!(first.is_valid(&json!({"answer": 42})));
        assert!(!first.is_valid(&json!({})));
    }

    #[tokio::test]
    async fn tool_schema_admission_preserves_output_contract_validation() {
        let slots = Arc::new(HashMap::from([("tool".to_owned(), OnceLock::new())]));
        let schema = Arc::new(
            json!({
                "type": "object",
                "properties": { "answer": { "type": "integer" } },
                "required": ["answer"]
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let validator = NegotiatedCatalog::contract_validator(&slots, "tool", &schema, false)
            .await
            .unwrap();
        assert!(validator.is_valid(&json!({"answer": 42})));
        assert!(!validator.is_valid(&json!({"answer": "42"})));
    }
}
