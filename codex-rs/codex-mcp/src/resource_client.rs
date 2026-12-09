use anyhow::Context;
use anyhow::Result;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceContent;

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
