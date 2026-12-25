//! Owns the MCP server refresh and startup progress payloads.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerRefreshResponse {
    /// Identifies this queued batch, not a completed startup. A pending batch
    /// may be replaced before a thread applies it. Absent on older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub refresh_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum McpServerStartupState {
    Starting,
    Ready,
    Failed,
    Cancelled,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStatusUpdatedNotification {
    pub thread_id: Option<String>,
    /// Correlates events from one attempt. A recovered connection may emit a
    /// standalone Ready with a new attempt ID. Absent on older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub startup_attempt_id: Option<String>,
    /// Explicit queued refresh that initiated this startup, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub refresh_id: Option<String>,
    pub name: String,
    pub status: McpServerStartupState,
    /// Diagnostic for this attempt's failed state, not a previous failure.
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStartupFailure {
    pub server: String,
    pub error: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStartupCompletedNotification {
    pub thread_id: Option<String>,
    /// Matches the initial statuses for this attempt; absent on older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub startup_attempt_id: Option<String>,
    /// Explicit queued refresh that initiated this startup, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub refresh_id: Option<String>,
    /// Initial terminal outcomes. Each server appears in exactly one list.
    /// These lists do not reflect later reconnects or runtime publication.
    pub ready: Vec<String>,
    pub failed: Vec<McpServerStartupFailure>,
    pub cancelled: Vec<String>,
}
