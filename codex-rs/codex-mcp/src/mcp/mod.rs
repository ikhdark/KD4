mod status_session;
pub use status_session::McpStatusSessionCache;
pub use status_session::McpStatusSessionRequest;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use async_channel::unbounded;
use codex_config::Constrained;
use codex_config::McpServerConfig;
use codex_config::types::AppToolApproval;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceTemplate;
use codex_protocol::mcp::Tool;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use rmcp::model::ElicitationCapability;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use tokio_util::sync::CancellationToken;

use crate::ResolvedMcpCatalog;
use crate::connection_manager::McpConnectionManager;
use crate::connection_manager::McpServerCollectionError;
use crate::connection_manager::StatusCatalogRefreshError;
use crate::runtime::McpRuntimeContext;
/// Separator shared by model-name budgeting and legacy hook names.
pub const MCP_TOOL_NAME_DELIMITER: &str = "__";
/// Historical wire prefix retained for MCP hooks and prefixed model names.
pub const LEGACY_MCP_TOOL_NAME_PREFIX: &str = "mcp__";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpSnapshotDetail {
    #[default]
    Full,
    ToolsOnly,
}

impl McpSnapshotDetail {
    fn include_resources(self) -> bool {
        matches!(self, Self::Full)
    }
}

pub fn qualified_mcp_tool_name_prefix(server_name: &str) -> String {
    sanitize_responses_api_tool_name(&format!(
        "{LEGACY_MCP_TOOL_NAME_PREFIX}{server_name}{MCP_TOOL_NAME_DELIMITER}"
    ))
}

/// Returns true when MCP permission prompts should resolve as approved instead
/// of being shown to the user.
pub fn mcp_permission_prompt_is_auto_approved(
    approval_policy: AskForApproval,
    permission_profile: &PermissionProfile,
    context: McpPermissionPromptAutoApproveContext,
) -> bool {
    if context.tool_approval_mode == Some(AppToolApproval::Approve) {
        return true;
    }

    if approval_policy != AskForApproval::Never {
        return false;
    }

    match permission_profile {
        PermissionProfile::Disabled | PermissionProfile::External { .. } => true,
        PermissionProfile::Managed { file_system, .. } => {
            file_system.to_sandbox_policy().has_full_disk_write_access()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct McpPermissionPromptAutoApproveContext {
    pub tool_approval_mode: Option<AppToolApproval>,
}

/// Long-lived settings for MCP process launch, approvals and discovery.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Codex home scope for retained stdio status sessions.
    pub codex_home: PathBuf,
    /// Approval policy used for MCP tool calls and MCP elicitation requests.
    pub approval_policy: Constrained<AskForApproval>,
    /// Whether model-visible MCP tool namespaces should keep the legacy
    /// `mcp__` prefix.
    pub prefix_mcp_tool_names: bool,
    /// Client-side elicitation capabilities advertised during MCP initialization.
    pub client_elicitation_capability: ElicitationCapability,
    /// Resolved MCP registrations keyed by logical server name.
    pub mcp_server_catalog: ResolvedMcpCatalog,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPluginProvenance {
    plugin_display_names_by_mcp_server_name: HashMap<String, Vec<String>>,
    plugin_ids_by_mcp_server_name: HashMap<String, String>,
    selected_plugin_mcp_server_names: HashSet<String>,
}

impl ToolPluginProvenance {
    pub fn plugin_display_names_for_mcp_server_name(&self, server_name: &str) -> &[String] {
        self.plugin_display_names_by_mcp_server_name
            .get(server_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_id_for_mcp_server_name(&self, server_name: &str) -> Option<&str> {
        self.plugin_ids_by_mcp_server_name
            .get(server_name)
            .map(String::as_str)
    }

    pub(crate) fn is_selected_plugin_mcp_server(&self, server_name: &str) -> bool {
        self.selected_plugin_mcp_server_names.contains(server_name)
    }

    fn from_config(config: &McpConfig) -> Self {
        Self::for_servers(config, None)
    }

    fn for_servers(config: &McpConfig, servers: Option<&HashMap<String, McpServerConfig>>) -> Self {
        let includes = |name: &str| servers.is_none_or(|servers| servers.contains_key(name));
        let mut tool_plugin_provenance = Self::default();
        for (server_name, attribution) in config
            .mcp_server_catalog
            .plugin_attributions()
            .filter(|(name, _)| includes(name))
        {
            tool_plugin_provenance
                .plugin_display_names_by_mcp_server_name
                .insert(
                    server_name.to_owned(),
                    vec![attribution.display_name().to_string()],
                );
            tool_plugin_provenance
                .plugin_ids_by_mcp_server_name
                .insert(server_name.to_owned(), attribution.plugin_id().to_string());
        }
        tool_plugin_provenance
            .selected_plugin_mcp_server_names
            .extend(
                config
                    .mcp_server_catalog
                    .selected_plugin_server_names()
                    .filter(|name| includes(name))
                    .map(str::to_string),
            );

        tool_plugin_provenance
    }
}

pub fn configured_mcp_servers(config: &McpConfig) -> HashMap<String, McpServerConfig> {
    config.mcp_server_catalog.configured_servers()
}

fn selected_mcp_servers<'a>(
    config: &McpConfig,
    names: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, McpServerConfig> {
    names.into_iter().filter_map(|name| {
        config.mcp_server_catalog.server(name)
            .map(|server| (name.to_owned(), server.config().clone()))
    }).collect()
}

pub fn tool_plugin_provenance(config: &McpConfig) -> ToolPluginProvenance {
    ToolPluginProvenance::from_config(config)
}

pub async fn read_mcp_resource(
    config: &McpConfig,
    runtime_context: McpRuntimeContext,
    server: &str,
    uri: &str,
) -> anyhow::Result<ReadResourceResult> {
    let mcp_servers = selected_mcp_servers(config, std::iter::once(server));
    let (tx_event, rx_event) = unbounded();
    drop(rx_event);
    let cancel_token = CancellationToken::new();
    let _cancel_on_exit = cancel_token.clone().drop_guard();
    let manager = McpConnectionManager::new_with_tool_discovery(
        &mcp_servers,
        &config.approval_policy,
        String::new(),
        tx_event,
        cancel_token.clone(),
        PermissionProfile::default(),
        runtime_context,
        config.prefix_mcp_tool_names,
        config.client_elicitation_capability.clone(),
        /*supports_openai_form_elicitation*/ false,
        ToolPluginProvenance::default(),
        /*elicitation_lifecycle*/ None,
        crate::elicitation::ElicitationRequestRouter::default(),
        /*previous_manager*/ None,
        /*discover_tools*/ false,
        /*defer_optional_servers*/ false,
    )
    .await;

    let result = manager
        .read_resource(server, ReadResourceRequestParams::new(uri))
        .await;
    cancel_token.cancel();
    result
}

#[derive(Debug, Clone)]
pub struct McpServerStatusSnapshot {
    pub server_infos: HashMap<String, McpServerInfo>,
    pub tools_by_server: HashMap<String, HashMap<String, Tool>>,
    pub resources: HashMap<String, Vec<Resource>>,
    pub resource_templates: HashMap<String, Vec<ResourceTemplate>>,
    pub tool_errors: Vec<McpServerCollectionError>,
    pub resource_errors: Vec<McpServerCollectionError>,
    /// Selected servers in lexicographic order, including unavailable servers.
    pub server_names: Vec<String>,
}

pub async fn collect_mcp_server_status_snapshot_with_detail(
    config: &McpConfig,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    detail: McpSnapshotDetail,
) -> McpServerStatusSnapshot {
    collect_mcp_server_status_snapshot_impl(
        config,
        submit_id,
        runtime_context,
        detail,
        None,
        None,
    )
    .await
}

pub async fn collect_mcp_server_status_snapshot_for_servers_with_detail(
    config: &McpConfig,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    detail: McpSnapshotDetail,
    selected_server_names: &[String],
) -> McpServerStatusSnapshot {
    collect_mcp_server_status_snapshot_impl(
        config,
        submit_id,
        runtime_context,
        detail,
        Some(selected_server_names),
        None,
    )
    .await
}

async fn collect_mcp_server_status_snapshot_impl(
    config: &McpConfig,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    detail: McpSnapshotDetail,
    selected_server_names: Option<&[String]>,
    reuse: Option<(&McpStatusSessionCache, McpStatusSessionRequest)>,
) -> McpServerStatusSnapshot {
    let mcp_servers = match selected_server_names {
        Some(names) => selected_mcp_servers(config, names.iter().map(String::as_str)),
        None => configured_mcp_servers(config),
    };
    let mut slot = None;
    let mut warm_listing_error = None;
    let mut reuse_context = None;
    if let Some((cache, request)) = reuse {
        if let Ok(mut locked) = cache.slot.try_lock() {
            let retained = locked.take();
            let key = status_session::eligible_status_key(config, &mcp_servers, &request).await;
            let retained = match retained {
                Some(retained) if retained.matches(key.as_ref(), &request)
                    && retained.manager.status_scope_matches(
                        &retained.key.server, config, &runtime_context,
                    ) =>
                {
                    // A stale pipe can look healthy until its first write.
                    // Do the required tool discovery before starting the other
                    // servers, so a cold replacement never replays their work.
                    match retained.manager.refresh_status_tools(&retained.key.server).await {
                        Ok(()) => Some(retained),
                        Err(StatusCatalogRefreshError::Disconnected) => {
                            retained.manager.shutdown().await;
                            None
                        }
                        Err(StatusCatalogRefreshError::Listing(error)) => {
                            warm_listing_error = Some(error);
                            Some(retained)
                        }
                    }
                }
                Some(retained) => {
                    retained.manager.shutdown().await;
                    None
                }
                None => None,
            };
            slot = Some(locked);
            reuse_context = key.map(|key| (cache, request, key, retained));
        }
    }
    if mcp_servers.is_empty() {
        return McpServerStatusSnapshot {
            server_infos: HashMap::new(),
            tools_by_server: HashMap::new(),
            resources: HashMap::new(),
            resource_templates: HashMap::new(),
            tool_errors: Vec::new(),
            resource_errors: Vec::new(),
            server_names: Vec::new(),
        };
    }

    let mut server_names: Vec<_> = mcp_servers.keys().cloned().collect();
    server_names.sort_unstable();

    let (tx_event, rx_event) = unbounded();
    drop(rx_event);

    let cancel_token = CancellationToken::new();
    let cancel_on_exit = cancel_token.clone().drop_guard();
    let previous = reuse_context.as_ref().and_then(|(_, _, _, retained)| retained.as_ref());
    let mut mcp_connection_manager = McpConnectionManager::new_with_tool_discovery(
        &mcp_servers,
        &config.approval_policy,
        submit_id,
        tx_event,
        cancel_token.clone(),
        PermissionProfile::default(),
        runtime_context,
        config.prefix_mcp_tool_names,
        config.client_elicitation_capability.clone(),
        /*supports_openai_form_elicitation*/ false,
        ToolPluginProvenance::for_servers(config, Some(&mcp_servers)),
        /*elicitation_lifecycle*/ None,
        crate::elicitation::ElicitationRequestRouter::default(),
        previous.map(|entry| &entry.manager),
        /*discover_tools*/ true,
        /*defer_optional_servers*/ false,
    )
    .await;
    let reused = previous.filter(|entry| {
        mcp_connection_manager.shares_status_client(&entry.manager, &entry.key.server)
    });
    let warm_server = reused.map(|entry| entry.key.server.as_str());

    let server_observations = futures::future::join_all(mcp_servers.keys().map(|name| {
        let manager = &mcp_connection_manager;
        let warm_error = warm_listing_error.as_ref();
        async move {
            if warm_server == Some(name.as_str()) {
                warm_error.cloned()
            } else {
                manager.wait_for_status_tool_catalog(name).await.err()
            }
        }
    }));
    // Resource operations start independently and already wait per server.
    // Keep the tool view after its own readiness observations.
    let (tool_errors, resources, resource_templates) = tokio::join!(
        server_observations,
        async {
            if detail.include_resources() {
                mcp_connection_manager.list_all_resources(|_| true).await
            } else {
                crate::McpServerCollection::default()
            }
        },
        async {
            if detail.include_resources() {
                mcp_connection_manager.list_all_resource_templates(|_| true).await
            } else {
                crate::McpServerCollection::default()
            }
        },
    );
    let warm_listing_failed = warm_server.is_some_and(|server| {
        tool_errors.iter().flatten().any(|error| error.server == server)
    });
    let mut snapshot = collect_mcp_server_status_snapshot_from_manager(
        &mcp_connection_manager,
        server_names,
        resources,
        resource_templates,
        tool_errors.into_iter().flatten().collect(),
    )
    .await;

    if let Some(warm_server) = warm_server.filter(|_| warm_listing_failed) {
        // A failed fresh discovery must not publish metadata or inventories
        // from the older negotiated session.
        snapshot.server_infos.remove(warm_server);
        snapshot.tools_by_server.remove(warm_server);
        snapshot.resources.remove(warm_server);
        snapshot.resource_templates.remove(warm_server);
    }
    let shared_client = reused.is_some();
    if let Some((cache, request, key, previous)) = reuse_context {
        let server = &key.server;
        let valid = snapshot.server_infos.contains_key(server)
            && !snapshot.tool_errors.iter().any(|error| error.server == *server)
            && !snapshot.resource_errors.iter().any(|error| error.server == *server)
            && request.is_current()
            && mcp_connection_manager.can_retain_status_client(server).await;
        if valid {
            // Retain one client, never the other servers selected on the same page.
            mcp_connection_manager.retain_status_client(server);
            let retained_until = if shared_client {
                previous.as_ref().map(|entry| entry.max_age)
            } else {
                None
            };
            let startup_guard = if shared_client {
                // The reused client is a child of the original startup token.
                previous.expect("shared client has a previous owner").startup_guard
            } else {
                cancel_on_exit
            };
            if let Some(ref mut slot) = slot {
                cache.publish(slot, key, mcp_connection_manager, startup_guard, request, retained_until);
                return snapshot;
            }
        }
    }
    // A borrowed client must also be retired on a mid-request error.
    cancel_token.cancel();
    snapshot
}

/// The Responses API requires tool names to match `^[a-zA-Z0-9_-]+$`.
/// MCP server/tool names are user-controlled, so sanitize the fully-qualified
/// name we expose to the model by replacing any disallowed character with `_`.
pub(crate) fn sanitize_responses_api_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            sanitized.push(c);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    }
}

fn protocol_tool_from_rmcp_tool(
    tool: &rmcp::model::Tool,
) -> Result<Tool, (&'static str, serde_json::Error)> {
    let tool = Tool {
        name: tool.name.to_string(),
        title: tool.title.clone(),
        description: tool.description.as_deref().map(str::to_owned),
        input_schema: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
        output_schema: tool.output_schema.as_deref().cloned().map(serde_json::Value::Object),
        annotations: convert_mcp_optional(&tool.annotations).map_err(|err| ("serialize", err))?,
        icons: convert_mcp_icons(&tool.icons).map_err(|err| ("serialize", err))?,
        meta: convert_mcp_optional(&tool.meta).map_err(|err| ("serialize", err))?,
    };
    tool.validate_mcp().map_err(|err| ("convert", err))?;
    Ok(tool)
}

fn convert_mcp_optional<T: serde::Serialize>(
    value: &Option<T>,
) -> Result<Option<serde_json::Value>, serde_json::Error> {
    value.as_ref().map(serde_json::to_value).transpose()
}

fn convert_mcp_icons(
    icons: &Option<Vec<rmcp::model::Icon>>,
) -> Result<Option<Vec<serde_json::Value>>, serde_json::Error> {
    icons.as_ref().map(|icons| icons.iter().map(serde_json::to_value).collect()).transpose()
}

fn protocol_template_from_rmcp(
    template: rmcp::model::ResourceTemplate,
) -> Result<ResourceTemplate, serde_json::Error> {
    let template = ResourceTemplate {
        annotations: convert_mcp_optional(&template.annotations)?,
        uri_template: template.uri_template,
        name: template.name,
        title: template.title,
        description: template.description,
        mime_type: template.mime_type,
        icons: convert_mcp_icons(&template.icons)?,
        meta: convert_mcp_optional(&template.meta)?,
    };
    template.validate_mcp()?;
    Ok(template)
}

fn convert_mcp_resources(
    resources: HashMap<String, Vec<rmcp::model::Resource>>,
    errors: &mut Vec<McpServerCollectionError>,
) -> HashMap<String, Vec<Resource>> {
    resources
        .into_iter()
        .map(|(name, resources)| {
            let resources = resources
                .into_iter()
                .filter_map(|resource| {
                    let uri = resource.uri.clone();
                    match crate::resource_client::resource_from_rmcp(resource) {
                        Ok(resource) => Some(resource),
                        Err(err) => {
                            tracing::warn!(server = %name, uri = %uri, "Failed to convert MCP resource: {err}");
                            errors.push(McpServerCollectionError::new(
                                name.clone(),
                                format!("Failed to convert MCP resource {uri:?}"),
                            ));
                            None
                        }
                    }
                })
                .collect::<Vec<_>>();
            (name, resources)
        })
        .collect::<HashMap<_, _>>()
}

fn convert_mcp_resource_templates(
    resource_templates: HashMap<String, Vec<rmcp::model::ResourceTemplate>>,
    errors: &mut Vec<McpServerCollectionError>,
) -> HashMap<String, Vec<ResourceTemplate>> {
    resource_templates
        .into_iter()
        .map(|(name, templates)| {
            let templates = templates
                .into_iter()
                .filter_map(|template| {
                    let uri_template = template.uri_template.clone();
                    let template_name = template.name.clone();
                    let converted = protocol_template_from_rmcp(template);
                    match converted {
                        Ok(template) => Some(template),
                        Err(err) => {
                            tracing::warn!(server = %name, "Failed to convert MCP resource template (uri_template={uri_template:?}, name={template_name:?}): {err}");
                            errors.push(McpServerCollectionError::new(
                                name.clone(),
                                format!("Failed to convert MCP resource template {template_name:?} ({uri_template:?})"),
                            ));
                            None
                        }
                    }
                })
                .collect::<Vec<_>>();
            (name, templates)
        })
        .collect::<HashMap<_, _>>()
}

async fn collect_mcp_server_status_snapshot_from_manager(
    mcp_connection_manager: &McpConnectionManager,
    server_names: Vec<String>,
    resources: crate::McpServerCollection<rmcp::model::ListResourcesResult>,
    resource_templates: crate::McpServerCollection<rmcp::model::ListResourceTemplatesResult>,
    mut tool_errors: Vec<McpServerCollectionError>,
) -> McpServerStatusSnapshot {
    let (tools, server_infos) = tokio::join!(
        mcp_connection_manager.list_all_tools_snapshot(),
        mcp_connection_manager.list_available_server_infos(),
    );

    let mut tools_by_server = HashMap::<String, HashMap<String, Tool>>::new();
    for tool_info in tools.iter() {
        let tool = match protocol_tool_from_rmcp_tool(&tool_info.tool) {
            Ok(tool) => tool,
            Err((stage, err)) => {
                let name = &tool_info.tool.name;
                tracing::warn!(server = %tool_info.server_name, "Failed to {stage} MCP tool {name:?}: {err}");
                tool_errors.push(McpServerCollectionError::new(
                    tool_info.server_name.clone(),
                    format!("Failed to {stage} MCP tool {name:?}"),
                ));
                continue;
            }
        };
        let tool_name = tool.name.clone();
        tools_by_server
            .entry(tool_info.server_name.clone())
            .or_default()
            .insert(tool_name, tool);
    }

    let mut resource_errors: Vec<_> = resources.errors.into_iter().chain(resource_templates.errors).collect();
    McpServerStatusSnapshot {
        server_infos,
        tools_by_server,
        tool_errors,
        resources: convert_mcp_resources(
            resources
                .results
                .into_iter()
                .map(|(server, page)| (server, page.resources))
                .collect(),
            &mut resource_errors,
        ),
        resource_templates: convert_mcp_resource_templates(
            resource_templates
                .results
                .into_iter()
                .map(|(server, page)| (server, page.resource_templates))
                .collect(),
            &mut resource_errors,
        ),
        resource_errors,
        server_names,
    }
}

