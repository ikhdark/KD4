//! Owns the initialize handshake payloads.

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::server_info::ServerBuildInfo;
use crate::protocol::server_info::ServerCapabilities;
use crate::protocol::server_info::ServerLocalWatermark;
use crate::protocol::server_info::ServerRuntimeInfo;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub client_info: ClientInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub capabilities: Option<InitializeCapabilities>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    /// Must be a valid HTTP header value.
    pub name: String,
    #[ts(optional = nullable)]
    pub title: Option<String>,
    pub version: String,
}

/// Client-declared capabilities negotiated during initialize.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct InitializeCapabilities {
    /// Opt into receiving experimental API methods and fields.
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub experimental_api: bool,
    /// Opt into `attestation/generate` requests for upstream `x-oai-attestation`.
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub request_attestation: bool,
    /// Allow downstream MCP servers to request OpenAI extended form elicitations.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mcp_server_openai_form_elicitation: bool,
    /// Opt into settled before/after file bodies (`effects`) on completed
    /// `fileChange` items. They repeat whole files and are omitted otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_change_effects: bool,
    /// Opt into a replacement connection when the server retires this stdio
    /// connection because its input or output backlog cannot be admitted. The
    /// server writes one `transport/stdioConnectionRetired` control frame (see
    /// `StdioConnectionRetiredNotification`). Parse it before application
    /// notifications, discard any interrupted line, and `initialize` again on
    /// the same pipes. Without opt-in the connection only closes. Ignored on
    /// other transports.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdio_reattach: bool,
    /// App-server notification method names to suppress for this connection
    /// (for example `thread/started`). Matching is exact and case-sensitive.
    /// Unrecognized names do not suppress any notification; the server logs
    /// their positions. Transport control frames are negotiated separately.
    /// At most 256 entries, each at most 1,024 UTF-8 bytes.
    #[schemars(length(max = 256))]
    #[ts(optional = nullable)]
    pub opt_out_notification_methods: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    pub user_agent: String,
    /// Absolute path to the server's $CODEX_HOME directory.
    pub codex_home: AbsolutePathBuf,
    /// Platform family for the running app-server target: `"windows"`.
    pub platform_family: String,
    /// Operating system for the running app-server target: `"windows"`.
    pub platform_os: String,
    /// Build metadata for the running app-server binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub build_info: Option<ServerBuildInfo>,
    /// Runtime provenance for the running app-server process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub runtime_info: Option<ServerRuntimeInfo>,
    /// Effective app-server capabilities advertised at initialize time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub server_capabilities: Option<ServerCapabilities>,
    /// Local fork watermark for desktop-visible runtime proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub local_watermark: Option<ServerLocalWatermark>,
}
