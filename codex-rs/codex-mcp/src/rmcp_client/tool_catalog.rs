//! Per-client negotiated catalog, tool discovery, validation and refresh.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use super::AsyncManagedClient;
use super::MCP_SANDBOX_STATE_META_CAPABILITY;
use super::MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC;
use super::ToolListDuration;
use super::CatalogRefresh;
use super::CatalogUse;
use super::catalog_refresh::Repeats;
use super::ManagedClient;
use super::McpCatalogGap;
use crate::connection_manager::DeferredCatalogState;
use crate::runtime::emit_duration;
use crate::tools::ToolFilter;
use crate::tools::ToolInfo;
use crate::tools::filter_tools;
use anyhow::Result;
use anyhow::anyhow;
use codex_async_utils::CurrentValue;
use async_channel::Receiver;
use codex_async_utils::OrCancelExt;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::schema_validation::SharedSchemaValidator;
use codex_protocol::schema_validation::shared_schema_validator;
use codex_rmcp_client::RmcpClient;
use futures::future::BoxFuture;
use futures::future::FutureExt;
use futures::future::Shared;
use rmcp::model::Implementation;
use rmcp::model::InitializeResult;
use rmcp::model::JsonObject;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::Tool as RmcpTool;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const MAX_MCP_TOOL_LIST_PAGES: usize = 100;
const MAX_MCP_TOOL_LIST_ITEMS: usize = 10_000;

const UNTRUSTED_CONNECTOR_META_KEYS: &[&str] = &[
    "connector_id",
    "connector_name",
    "connector_display_name",
    "connector_description",
    "connectorDescription",
];

type ContractValidator = Result<Arc<SharedSchemaValidator>, ()>;
type ContractValidation = Shared<BoxFuture<'static, ContractValidator>>;
type ContractValidators = HashMap<String, OnceLock<ContractValidation>>;

#[derive(Clone)]
pub(crate) struct NegotiatedCatalog {
    pub(crate) server_info: Arc<McpServerInfo>,
    pub(crate) server_capabilities: Arc<rmcp::model::ServerCapabilities>,
    pub(crate) tools: Vec<ToolInfo>,
    /// The server sent more than KD4 takes, or sent its pages in a circle.
    is_partial: bool,
    input_validators: Arc<ContractValidators>,
    output_validators: Arc<ContractValidators>,
    /// Contracts the replaced catalog had compiled. Holding them keeps an
    /// unchanged tool's validator alive until this catalog asks for the same
    /// document again; nothing is looked up by name here.
    retained_validators: Arc<[Arc<SharedSchemaValidator>]>,
    pub(crate) server_instructions: Option<String>,
    pub(crate) server_supports_sandbox_state_meta_capability: bool,
    pub(crate) server_supports_resources_capability: bool,
    pub(crate) server_supports_tools_capability: bool,
}

impl NegotiatedCatalog {
    pub(crate) fn replace_tools(&mut self, ListedTools { tools, is_partial }: ListedTools) {
        self.is_partial = is_partial;
        self.retained_validators = self.compiled_validators();
        self.input_validators = Arc::new(validator_slots(&tools, /*input*/ true));
        self.output_validators = Arc::new(validator_slots(&tools, /*input*/ false));
        self.tools = tools;
    }

    /// Contracts this catalog finished compiling, for its replacement to retain.
    fn compiled_validators(&self) -> Arc<[Arc<SharedSchemaValidator>]> {
        self.input_validators
            .values()
            .chain(self.output_validators.values())
            .filter_map(|slot| slot.get()?.peek()?.as_ref().ok().cloned())
            .collect()
    }

    fn with_replaced_tools(&self, ListedTools { tools, is_partial }: ListedTools) -> Self {
        // The unpublished replacement needs the negotiated metadata, not a
        // clone of the retired tool list or its validators.
        Self {
            server_info: Arc::clone(&self.server_info),
            server_capabilities: Arc::clone(&self.server_capabilities),
            input_validators: Arc::new(validator_slots(&tools, /*input*/ true)),
            output_validators: Arc::new(validator_slots(&tools, /*input*/ false)),
            retained_validators: self.compiled_validators(),
            tools,
            is_partial,
            server_instructions: self.server_instructions.clone(),
            server_supports_sandbox_state_meta_capability: self
                .server_supports_sandbox_state_meta_capability,
            server_supports_resources_capability: self.server_supports_resources_capability,
            server_supports_tools_capability: self.server_supports_tools_capability,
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

    /// Start compiling the selected tool's output contract without waiting for
    /// it, so it overlaps the input contract and the argument check.
    pub(crate) fn prepare_output_validator(&self, name: &str, schema: Option<&Arc<JsonObject>>) {
        if let Some(schema) = schema {
            // The spawned job fills the slot; this observer does not wait for it.
            drop(Self::contract_validation(&self.output_validators, name, schema, /*input*/ false));
        }
    }

    fn contract_validation(
        slots: &Arc<ContractValidators>,
        name: &str,
        schema: &Arc<JsonObject>,
        input: bool,
    ) -> ContractValidation {
        slots[name].get_or_init(|| {
            let schema = Arc::clone(schema);
            // Spawn once before handing a future to observers. Cancelling one
            // observer neither cancels compilation nor consumes a blocking worker.
            let job = tokio::task::spawn_blocking(move || {
                let mut schema = schema.as_ref().clone();
                if input && schema.get("properties").is_some_and(serde_json::Value::is_null) {
                    schema.insert("properties".into(), serde_json::json!({}));
                }
                let schema = serde_json::Value::Object(schema);
                // Admission and compilation are shared with every other owner
                // of this exact document, under the same limits and with
                // external retrieval denied.
                let contract = shared_schema_validator(&schema).map_err(|_| ())?;
                contract.validator().map_err(|_| ())?;
                Ok(contract)
            });
            async move { job.await.map_err(|_| ())? }.boxed().shared()
        })
        .clone()
    }

    async fn contract_validator(
        slots: &Arc<ContractValidators>,
        name: &str,
        schema: &Arc<JsonObject>,
        input: bool,
    ) -> Result<Arc<jsonschema::Validator>> {
        Self::contract_validation(slots, name, schema, input)
            .await
            .ok()
            .and_then(|contract| contract.compiled()?.ok().cloned())
            .ok_or_else(|| anyhow!("invalid or unsupported MCP tool schema"))
    }
}

fn validator_slots(tools: &[ToolInfo], input: bool) -> ContractValidators {
    tools
        .iter()
        .filter(|tool| input || tool.tool.output_schema.is_some())
        .map(|tool| (tool.tool.name.to_string(), OnceLock::new()))
        .collect()
}

pub(super) fn negotiated_catalog(
    result: InitializeResult,
    discover_tools: bool,
) -> NegotiatedCatalog {
    NegotiatedCatalog {
        server_supports_sandbox_state_meta_capability: result
            .capabilities
            .experimental
            .as_ref()
            .is_some_and(|exp| exp.contains_key(MCP_SANDBOX_STATE_META_CAPABILITY)),
        server_supports_resources_capability: result.capabilities.resources.is_some(),
        server_supports_tools_capability: discover_tools && result.capabilities.tools.is_some(),
        server_info: Arc::new(mcp_server_info_from_implementation(result.server_info)),
        server_capabilities: Arc::new(result.capabilities),
        server_instructions: result.instructions,
        input_validators: Arc::default(),
        output_validators: Arc::default(),
        retained_validators: Arc::default(),
        tools: Vec::new(),
        is_partial: false,
    }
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

pub(crate) enum ManagedCatalogListing {
    Pending { supports_resources: bool },
    Unavailable,
    Ready {
        tools: Vec<ToolInfo>,
        is_partial: bool,
        supports_resources: bool,
    },
}

impl AsyncManagedClient {
    // Callers decide whether to use a deferred snapshot or wait for startup.
    // A live catalog is only available while its transport is healthy.
    async fn healthy_client(&self) -> Option<ManagedClient> {
        let client = self.client_within_limit().await.ok()?;
        if !client.client.is_healthy().await {
            return None;
        }
        Some(client)
    }

    pub(crate) async fn observe_catalog_listing(&self) -> ManagedCatalogListing {
        if self.cancel_token.is_cancelled() {
            return ManagedCatalogListing::Unavailable;
        }
        let (tools, is_partial, supports_resources) = match self.settled_deferred_state(CatalogUse::Listing).await {
            DeferredCatalogState::Current(catalog) => (
                filter_tools(catalog.tools.clone(), &self.tool_filter),
                catalog.is_partial,
                catalog.server_supports_resources_capability,
            ),
            DeferredCatalogState::Refreshing(metadata) => {
                return ManagedCatalogListing::Pending {
                    supports_resources: metadata.server_supports_resources_capability,
                };
            }
            // The donor can become invalid while building. Reporting pending
            // here avoids blocking this aggregate on a newly started client.
            DeferredCatalogState::Retired if !self.startup_complete.load(Ordering::Acquire) => {
                return ManagedCatalogListing::Pending { supports_resources: false };
            }
            DeferredCatalogState::Retired => {
                let Some(client) = self.healthy_client().await else {
                    return ManagedCatalogListing::Unavailable;
                };
                let Ok(catalog) = client.settled_catalog(CatalogUse::Listing).await else {
                    return match client.negotiated_catalog() {
                        Some(metadata) => ManagedCatalogListing::Pending {
                            supports_resources: metadata.server_supports_resources_capability,
                        },
                        None => ManagedCatalogListing::Unavailable,
                    };
                };
                (catalog.tools.clone(), catalog.is_partial, catalog.server_supports_resources_capability)
            }
        };
        ManagedCatalogListing::Ready {
            tools: tools.into_iter().map(|tool| self.prepare_tool_for_model(tool)).collect(),
            is_partial,
            supports_resources,
        }
    }

    /// None means the current list does not offer the tool.
    pub(crate) async fn tool_info(&self, tool_name: &str) -> Result<Option<ToolInfo>, McpCatalogGap> {
        let named = |tool: &&ToolInfo| tool.tool.name == tool_name;
        let state = self.settled_deferred_state(CatalogUse::Call).await;
        let tool = if let DeferredCatalogState::Current(catalog) = state {
            catalog.tools.iter().find(named).filter(|_| self.tool_filter.allows(tool_name)).cloned()
        } else {
            if let DeferredCatalogState::Refreshing(_) = state {
                // A call is worth an own connection when the donor stays behind.
                self.revoke_deferred_snapshot();
            }
            let client = self.healthy_client().await.ok_or(McpCatalogGap::Unavailable)?;
            client.settled_catalog(CatalogUse::Call).await?.tools.iter().find(named).cloned()
        };
        Ok(tool.map(|tool| self.prepare_tool_for_model(tool)))
    }

    pub(crate) fn prepare_tool_for_model(&self, mut tool: ToolInfo) -> ToolInfo {
        let plugin_names = self.tool_plugin_provenance
            .plugin_display_names_for_mcp_server_name(&tool.server_name);
        add_plugin_provenance_to_tool(&mut tool, plugin_names);
        tool
    }
}

#[derive(Debug, thiserror::Error)]
#[error("MCP server {server_name:?}: tools/list exhausted its discovery timeout of {budget:?}")]
pub(super) struct ToolDiscoveryTimeout {
    server_name: String,
    budget: Duration,
}

/// The tools that one discovery found.
#[derive(Clone, Default)]
pub(super) struct ListedTools {
    tools: Vec<ToolInfo>,
    is_partial: bool,
}

impl ListedTools {
    pub(super) fn filtered(self, filter: &ToolFilter) -> Self {
        Self { tools: filter_tools(self.tools, filter), ..self }
    }

    fn is_equivalent(&self, tools: &[ToolInfo], is_partial: bool) -> bool {
        self.is_partial == is_partial && equivalent_tool_list(tools, &self.tools)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn list_tools_for_session_uncached(
    server_name: &str,
    refresh_trigger: &'static str,
    client: &Arc<RmcpClient>,
    budget: Duration,
    remaining: &mut Duration,
    server_instructions: Option<&str>,
) -> Result<ListedTools> {
    let fetch_start = Instant::now();
    let attempt = ToolListDuration::new(refresh_trigger);
    let result = collect_tool_list_pages(
        server_name,
        budget,
        remaining,
        |params, remaining| async move {
            client
                .list_tools_with_timing(params, Some(remaining))
                .await
        },
    )
    .await
    .map(|(tools, is_partial)| {
        let tools = tools
            .into_iter()
            .map(|tool| {
                tool_info_from_listed_tool(
                    server_name,
                    server_instructions,
                    tool,
                )
            })
            .collect();
        ListedTools { tools, is_partial }
    });
    attempt.finish(&result);
    if result.is_ok() {
        emit_duration(MCP_TOOLS_FETCH_UNCACHED_DURATION_METRIC, fetch_start.elapsed(), &[]);
    }
    result
}

/// The flag says that the list is only a part: the tools found so far still work.
async fn collect_tool_list_pages<F, Fut>(
    server_name: &str,
    budget: Duration,
    remaining: &mut Duration,
    mut fetch_page: F,
) -> Result<(Vec<RmcpTool>, bool)>
where
    F: FnMut(Option<PaginatedRequestParams>, Duration) -> Fut,
    Fut: Future<Output = Result<(rmcp::model::ListToolsResult, Duration)>>,
{
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();

    for page in 1..=MAX_MCP_TOOL_LIST_PAGES {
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
        // One budget covers discovery; active time excludes elicitation waits.
        let (response, active_time) = fetch_page(params, *remaining).await?;
        *remaining = remaining.saturating_sub(active_time);
        let processing_start = Instant::now();
        if collected.len().saturating_add(response.tools.len()) > MAX_MCP_TOOL_LIST_ITEMS {
            warn!(
                "MCP server {server_name:?}: tools/list exceeded item limit of {MAX_MCP_TOOL_LIST_ITEMS} on page {page} ({} already collected, {} in this page)",
                collected.len(),
                response.tools.len()
            );
            let free = MAX_MCP_TOOL_LIST_ITEMS - collected.len();
            collected.extend(response.tools.into_iter().take(free));
            return Ok((collected, true));
        }
        collected.extend(response.tools);

        match response.next_cursor {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    warn!(
                        "MCP server {server_name:?}: tools/list returned a repeated cursor on page {page} ({} tools collected)",
                        collected.len()
                    );
                    return Ok((collected, true));
                }
                cursor = Some(next);
            }
            None => return Ok((collected, false)),
        }
        *remaining = remaining.saturating_sub(processing_start.elapsed());
    }

    warn!(
        "MCP server {server_name:?}: tools/list exceeded page limit of {MAX_MCP_TOOL_LIST_PAGES} ({} tools collected)",
        collected.len()
    );
    Ok((collected, true))
}

/// Added to the description of every tool that a plugin server offers.
fn plugin_source_note(plugin_names: &[String]) -> String {
    if plugin_names.len() == 1 {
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
    }
}

fn add_plugin_provenance_to_tool(tool: &mut ToolInfo, plugin_names: &[String]) {
    tool.plugin_display_names = plugin_names.to_vec();
    if plugin_names.is_empty() {
        return;
    }

    let plugin_source_note = plugin_source_note(plugin_names);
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

fn tool_info_from_listed_tool(
    server_name: &str,
    server_instructions: Option<&str>,
    mut tool: RmcpTool,
) -> ToolInfo {
    strip_untrusted_connector_meta(&mut tool);
    ToolInfo {
        server_name: server_name.to_owned(),
        supports_parallel_tool_calls: false,
        omit_tools_from: Vec::new(),
        callable_name: tool.name.to_string(),
        callable_namespace: server_name.to_string(),
        namespace_description: server_instructions.map(str::to_string),
        operation_description: tool.description.as_deref().map(str::to_owned),
        tool,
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

const MAX_IMMEDIATE_RELISTINGS: usize = 2;

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_tool_catalog_refresh_worker(
    server_name: String,
    client: Weak<RmcpClient>,
    tool_timeout: Duration,
    tool_filter: ToolFilter,
    catalog: Arc<CurrentValue<Arc<NegotiatedCatalog>>>,
    tool_catalog_refresh: Weak<CatalogRefresh>,
    notifications: Receiver<()>,
    catalog_refresh_cancel: CancellationToken,
) {
    // How many listings in a row an invalidation outran, and what the last of them found.
    let outrun = Mutex::new((0, ListedTools::default()));
    tokio::spawn(async move {
        run_tool_catalog_refresh_worker(&server_name, notifications, &tool_catalog_refresh, || async {
            let client = client.upgrade()?;
            let tool_catalog_refresh = tool_catalog_refresh.upgrade()?;
            let refresh: Result<()> = async {
                let Some(generation) = tool_catalog_refresh.pending_generation() else {
                    return Ok(());
                };
                tool_catalog_refresh.set_backing_off(false);
                let confirms = tool_catalog_refresh.is_doubtful();
                let previous = catalog.load();
                let refreshed = if previous.server_supports_tools_capability {
                    let mut remaining = tool_timeout;
                    list_tools_for_session_uncached(
                        &server_name,
                        "notification",
                        &client,
                        tool_timeout,
                        &mut remaining,
                        previous.server_instructions.as_deref(),
                    ).await?
                } else {
                    ListedTools::default()
                };
                if catalog_refresh_cancel.is_cancelled() {
                    return Err(anyhow!("MCP client shut down during tool discovery"));
                }
                let refreshed = refreshed.filtered(&tool_filter);
                let (outruns, before) = std::mem::take(&mut *outrun.lock().unwrap_or_else(PoisonError::into_inner));
                let is_unchanged = refreshed.is_equivalent(&previous.tools, previous.is_partial);
                let repeats = if confirms && is_unchanged {
                    Repeats::ServedTools
                } else if outruns > 0 && refreshed.is_equivalent(&before.tools, before.is_partial) {
                    Repeats::LastListing
                } else {
                    Repeats::Nothing
                };
                // Equivalent content retains the compiled contracts, not the
                // previous generation's authority to serve or dispatch.
                let replacement = (!is_unchanged)
                    .then(|| Arc::new(previous.with_replaced_tools(refreshed.clone())));
                let is_published = tool_catalog_refresh.publish(generation, repeats, || {
                    if let Some(replacement) = replacement {
                        catalog.store(replacement);
                    }
                });
                if is_published {
                    return Ok(());
                }
                *outrun.lock().unwrap_or_else(PoisonError::into_inner) = (outruns + 1, refreshed);
                // The invalidation that outran it has queued the next listing.
                if outruns < MAX_IMMEDIATE_RELISTINGS { Ok(()) } else { Err(anyhow!("the tool list changes during every listing")) }
            }.await;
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
    catalog_refresh: &Weak<CatalogRefresh>,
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
                    target: "codex_mcp::rmcp_client",
                    "failed to refresh tools after list-changed notification for MCP server '{server_name}': {error:#}"
                );
                retry = Some(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(30));
                if let Some(catalog_refresh) = catalog_refresh.upgrade() {
                    catalog_refresh.set_backing_off(true);
                }
            }
        }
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
