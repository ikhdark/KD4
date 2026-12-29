//! MCP server, resource and tool-call records, including elicitation payloads.

mod elicitation;
mod startup;
pub(super) mod tool_call;

pub use elicitation::*;

use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::Resource as McpResource;
pub use codex_protocol::mcp::ResourceContent as McpResourceContent;
use codex_protocol::mcp::ResourceTemplate as McpResourceTemplate;
use codex_protocol::mcp::Tool as McpTool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use ts_rs::TS;
pub use startup::McpServerRefreshResponse;
pub use startup::McpServerStartupCompletedNotification;
pub use startup::McpServerStartupFailure;
pub use startup::McpServerStartupState;
pub use startup::McpServerStatusUpdatedNotification;
pub use tool_call::McpServerToolCallParams;
pub use tool_call::McpServerToolCallResponse;
pub use tool_call::McpToolCallError;
pub use tool_call::McpToolCallProgressNotification;
pub use tool_call::McpToolCallResult;
pub use tool_call::McpToolContentAttributes;
pub use tool_call::McpToolContentBlock;

/// Limit the number of MCP servers contacted by a single inventory request.
pub const MCP_STATUS_MAX_PAGE_SIZE: u32 = 100;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ListMcpServerStatusParams {
    /// Opaque pagination cursor returned by a previous call.
    #[ts(optional = nullable)]
    pub cursor: Option<String>,
    /// Maximum servers per page, from 0 to 100. Omission or null means 100;
    /// zero is accepted as a one-server page so pagination still makes progress.
    #[schemars(range(min = 0, max = "MCP_STATUS_MAX_PAGE_SIZE"))]
    #[ts(optional = nullable)]
    pub limit: Option<u32>,
    /// Controls how much MCP inventory data to fetch for each server.
    /// Defaults to `Full`. Use `toolsOnly` if resources
    /// and resource templates are not needed.
    #[ts(optional = nullable)]
    pub detail: Option<McpServerStatusDetail>,
    #[ts(optional = nullable)]
    pub thread_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub enum McpServerStatusDetail {
    Full,
    // The desktop app also asks for the sign-in state of each server. This build
    // reports none, so both words mean the same here.
    #[serde(alias = "toolsAndAuthOnly")]
    ToolsOnly,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStatus {
    pub name: String,
    /// Winning plugin registration, not an identity supplied by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub plugin_id: Option<String>,
    pub server_info: Option<McpServerInfo>,
    /// Capabilities advertised at initialization, including extension settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<BTreeMap<String, JsonValue>>")]
    #[ts(as = "Option<BTreeMap<String, JsonValue>>")]
    pub server_capabilities: Option<JsonValue>,
    pub tools: std::collections::HashMap<String, McpTool>,
    /// Local conversion errors for this server's tool inventory, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tool_errors: Option<Vec<String>>,
    pub resources: Vec<McpResource>,
    pub resource_templates: Vec<McpResourceTemplate>,
    /// Resource discovery or conversion errors. Nonempty means this server's resource inventory is incomplete.
    #[serde(default)]
    pub resource_errors: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ListMcpServerStatusResponse {
    pub data: Vec<McpServerStatus>,
    /// Opaque cursor to pass to the next call to continue after the last item.
    /// If None, there are no more items to return.
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Reads the full resource at the supplied MCP URI. The upstream
/// `resources/read` request has no portable range or continuation fields.
pub struct McpResourceReadParams {
    #[ts(optional = nullable)]
    pub thread_id: Option<String>,
    pub server: String,
    pub uri: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpResourceReadResponse {
    pub contents: Vec<McpResourceContent>,
}
