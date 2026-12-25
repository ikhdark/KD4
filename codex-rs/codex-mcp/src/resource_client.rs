use anyhow::Context;
use anyhow::Result;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceContent;
use async_channel::unbounded;
use codex_protocol::models::PermissionProfile;
use crate::connection_manager::McpConnectionManager;
use crate::mcp::McpConfig;
use crate::mcp::plugin_provenance::ToolPluginProvenance;
use crate::mcp::selected_mcp_servers;
use crate::runtime::McpRuntimeContext;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use tokio_util::sync::CancellationToken;

/// Contents returned after reading one MCP resource.
#[derive(Clone, Debug, PartialEq)]
pub struct McpResourceReadResult {
    /// Text or blob content returned for the requested resource.
    pub contents: Vec<ResourceContent>,
}

impl TryFrom<rmcp::model::ReadResourceResult> for McpResourceReadResult {
    type Error = anyhow::Error;

    fn try_from(result: rmcp::model::ReadResourceResult) -> Result<Self> {
        let contents = result
            .contents
            .into_iter()
            .map(resource_content_from_rmcp)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { contents })
    }
}

fn resource_content_from_rmcp(content: rmcp::model::ResourceContents) -> Result<ResourceContent> {
    Ok(match content {
        rmcp::model::ResourceContents::TextResourceContents {
            uri,
            mime_type,
            text,
            meta,
        } => ResourceContent::Text {
            uri,
            mime_type,
            text,
            meta: meta.map(|meta| serde_json::Value::Object(meta.0)),
        },
        rmcp::model::ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            meta,
        } => ResourceContent::Blob {
            uri,
            mime_type,
            blob,
            meta: meta.map(|meta| serde_json::Value::Object(meta.0)),
        },
        _ => anyhow::bail!("unsupported MCP resource contents"),
    })
}

pub(crate) fn resource_from_rmcp(resource: rmcp::model::Resource) -> Result<Resource> {
    let rmcp::model::Resource {
        uri,
        name,
        title,
        description,
        mime_type,
        size,
        icons,
        meta,
        annotations,
        ..
    } = resource;

    Resource::validate_uri(&uri)?;
    let annotations = annotations
        .map(serde_json::to_value)
        .transpose()
        .context("failed to convert MCP resource annotations")?;
    let icons = icons
        .map(|icons| {
            icons
                .into_iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<Vec<_>>>()
        })
        .transpose()
        .context("failed to convert MCP resource icons")?;

    Ok(Resource {
        annotations,
        description,
        mime_type,
        name,
        size: size
            .map(i64::try_from)
            .transpose()
            .context("MCP resource size exceeds the supported range")?,
        title,
        uri,
        icons,
        meta: meta.map(|meta| serde_json::Value::Object(meta.0)),
    })
}

pub async fn read_mcp_resource(
    config: &McpConfig,
    workspace_access: tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>,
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
        ToolPluginProvenance::for_servers(config, Some(&mcp_servers)).with_workspace_access(workspace_access),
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
