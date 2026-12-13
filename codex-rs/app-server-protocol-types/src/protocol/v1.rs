use std::path::PathBuf;

use codex_protocol::ThreadId;
pub use codex_protocol::protocol::GitSha;
use codex_protocol::protocol::SessionSource;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::common::AuthMode;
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS)]
#[serde(from = "ConversationSummarySelector")]
#[ts(as = "ConversationSummarySelector")]
pub enum GetConversationSummaryParams {
    #[serde(untagged)]
    RolloutPath {
        #[serde(rename = "rolloutPath")]
        rollout_path: PathBuf,
    },
    #[serde(untagged)]
    ThreadId {
        #[serde(rename = "conversationId")]
        conversation_id: ThreadId,
    },
}

// Reject only the other selector, even when it is explicitly null. Unrelated
// extension fields remain accepted and the public Rust variants stay unchanged.
#[derive(Deserialize, JsonSchema, TS)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum ConversationSummarySelector {
    RolloutPath {
        rollout_path: PathBuf,
        #[serde(
            rename = "conversationId",
            default,
            deserialize_with = "reject_summary_selector"
        )]
        #[schemars(schema_with = "absent_summary_selector_schema")]
        #[ts(optional, type = "never")]
        _conversation_id: Option<()>,
    },
    ThreadId {
        conversation_id: ThreadId,
        #[serde(
            rename = "rolloutPath",
            default,
            deserialize_with = "reject_summary_selector"
        )]
        #[schemars(schema_with = "absent_summary_selector_schema")]
        #[ts(optional, type = "never")]
        _rollout_path: Option<()>,
    },
}

fn reject_summary_selector<'de, D: serde::Deserializer<'de>>(
    _deserializer: D,
) -> Result<Option<()>, D::Error> {
    Err(serde::de::Error::custom("expected exactly one conversation selector"))
}

fn absent_summary_selector_schema(
    _generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    schemars::schema::Schema::Bool(false)
}

impl From<ConversationSummarySelector> for GetConversationSummaryParams {
    fn from(selector: ConversationSummarySelector) -> Self {
        match selector {
            ConversationSummarySelector::RolloutPath { rollout_path, .. } => {
                Self::RolloutPath { rollout_path }
            }
            ConversationSummarySelector::ThreadId { conversation_id, .. } => {
                Self::ThreadId { conversation_id }
            }
        }
    }
}

impl JsonSchema for GetConversationSummaryParams {
    fn schema_name() -> String {
        "GetConversationSummaryParams".to_owned()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        ConversationSummarySelector::json_schema(generator)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GetConversationSummaryResponse {
    pub summary: ConversationSummary,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub conversation_id: ThreadId,
    pub path: PathBuf,
    pub preview: String,
    pub timestamp: Option<String>,
    pub updated_at: Option<String>,
    pub model_provider: String,
    pub cwd: PathBuf,
    pub cli_version: String,
    pub source: SessionSource,
    pub git_info: Option<ConversationGitInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub struct ConversationGitInfo {
    pub sha: Option<String>,
    pub branch: Option<String>,
    pub origin_url: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffToRemoteResponse {
    pub sha: GitSha,
    pub diff: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffToRemoteParams {
    pub cwd: PathBuf,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GetAuthStatusParams {
    #[ts(optional = nullable)]
    pub include_token: Option<bool>,
    #[ts(optional = nullable)]
    pub refresh_token: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct GetAuthStatusResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub requires_openai_auth: Option<bool>,
    pub auth_method: Option<AuthMode>,
    pub auth_token: Option<String>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Serialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Tools {
    pub web_search: Option<bool>,
}

impl std::fmt::Debug for GetAuthStatusResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GetAuthStatusResponse")
            .field("auth_method", &self.auth_method)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}
