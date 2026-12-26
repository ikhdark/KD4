//! Owns the reported status of configured MCP servers.

use std::collections::HashMap;

use async_channel::unbounded;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceTemplate;
use codex_protocol::mcp::Tool;
use codex_protocol::models::PermissionProfile;
use tokio_util::sync::CancellationToken;

use crate::connection_manager::McpConnectionManager;
use crate::connection_manager::McpServerCollectionError;
use crate::runtime::McpRuntimeContext;
use super::McpConfig;
use super::plugin_provenance::ToolPluginProvenance;
use super::selected_mcp_servers;

const RESOURCE_NOT_CONVERTED: &str = "Failed to convert MCP resource";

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

#[derive(Debug, Clone)]
pub struct McpServerStatusSnapshot {
    pub server_infos: HashMap<String, McpServerInfo>,
    pub server_capabilities: HashMap<String, serde_json::Value>,
    pub tools_by_server: HashMap<String, HashMap<String, Tool>>,
    pub resources: HashMap<String, Vec<Resource>>,
    pub resource_templates: HashMap<String, Vec<ResourceTemplate>>,
    pub tool_errors: Vec<McpServerCollectionError>,
    pub resource_errors: Vec<McpServerCollectionError>,
    /// Selected servers in lexicographic order, including unavailable servers.
    pub server_names: Vec<String>,
}

pub async fn collect_mcp_server_status_snapshot_for_servers_with_detail(
    config: &McpConfig,
    workspace_access: tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>,
    submit_id: String,
    runtime_context: McpRuntimeContext,
    detail: McpSnapshotDetail,
    selected_server_names: &[String],
) -> McpServerStatusSnapshot {
    let mcp_servers = selected_mcp_servers(config, selected_server_names.iter().map(String::as_str));
    if mcp_servers.is_empty() {
        return McpServerStatusSnapshot {
            server_infos: HashMap::new(),
            server_capabilities: HashMap::new(),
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
    let _cancel_on_exit = cancel_token.clone().drop_guard();
    let mcp_connection_manager = McpConnectionManager::new_with_tool_discovery(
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
        ToolPluginProvenance::for_servers(config, Some(&mcp_servers)).with_workspace_access(workspace_access),
        /*elicitation_lifecycle*/ None,
        crate::elicitation::ElicitationRequestRouter::default(),
        /*previous_manager*/ None,
        /*discover_tools*/ true,
        /*defer_optional_servers*/ false,
    )
    .await;
    let server_observations = futures::future::join_all(mcp_servers.keys().map(|name| {
        let manager = &mcp_connection_manager;
        async move { manager.wait_for_status_tool_catalog(name).await.err() }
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
    let snapshot = collect_mcp_server_status_snapshot_from_manager(
        &mcp_connection_manager,
        server_names,
        resources,
        resource_templates,
        tool_errors.into_iter().flatten().collect(),
    )
    .await;

    cancel_token.cancel();
    snapshot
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
                            tracing::warn!(target: super::LOG_TARGET, server = %name, uri = %uri, "{RESOURCE_NOT_CONVERTED}: {err}");
                            errors.push(McpServerCollectionError::new(
                                name.clone(),
                                format!("{RESOURCE_NOT_CONVERTED} {uri:?}"),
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
                            tracing::warn!(target: super::LOG_TARGET, server = %name, "Failed to convert MCP resource template (uri_template={uri_template:?}, name={template_name:?}): {err}");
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
    mut server_names: Vec<String>,
    mut resources: crate::McpServerCollection<rmcp::model::ListResourcesResult>,
    mut resource_templates: crate::McpServerCollection<rmcp::model::ListResourceTemplatesResult>,
    mut tool_errors: Vec<McpServerCollectionError>,
) -> McpServerStatusSnapshot {
    let (catalog, (mut server_infos, mut server_capabilities)) = tokio::join!(
        mcp_connection_manager.tool_catalog_snapshot(),
        mcp_connection_manager.list_available_server_metadata(),
    );

    // Use the final admission observation for every status field, even when
    // resource collection and tool discovery finished at different times.
    server_names.retain(|name| mcp_connection_manager.ensure_server_admitted(name).is_ok());
    let included = |name: &str| server_names.binary_search_by(|server| server.as_str().cmp(name)).is_ok();
    server_infos.retain(|name, _| included(name));
    server_capabilities.retain(|name, _| included(name));
    resources.results.retain(|name, _| included(name));
    resource_templates.results.retain(|name, _| included(name));
    resources.errors.retain(|error| included(&error.server));
    resource_templates.errors.retain(|error| included(&error.server));
    tool_errors.retain(|error| included(&error.server));

    for (servers, message) in [
        (&catalog.pending_servers, "MCP tool discovery is pending"),
        (&catalog.failed_servers, "MCP tool catalog is unavailable or incomplete"),
    ] {
        for server in servers {
            if included(server) && !tool_errors.iter().any(|error| &error.server == server) {
                tool_errors.push(McpServerCollectionError::new(server.clone(), message));
            }
        }
    }
    if catalog.revision.is_none() {
        for server in &server_names {
            if !tool_errors.iter().any(|error| &error.server == server) {
                tool_errors.push(McpServerCollectionError::new(
                    server.clone(), "MCP tool catalog changed while collecting status",
                ));
            }
        }
    }

    let mut tools_by_server = HashMap::<String, HashMap<String, Tool>>::new();
    for tool_info in catalog.tools.iter().filter(|tool| included(&tool.server_name)) {
        let tool = match protocol_tool_from_rmcp_tool(&tool_info.tool) {
            Ok(tool) => tool,
            Err((stage, err)) => {
                let name = &tool_info.tool.name;
                tracing::warn!(target: super::LOG_TARGET, server = %tool_info.server_name, "Failed to {stage} MCP tool {name:?}: {err}");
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
        server_capabilities,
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
