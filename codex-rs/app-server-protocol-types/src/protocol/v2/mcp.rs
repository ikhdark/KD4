use super::shared::v2_enum_from_core;
use codex_protocol::approvals::ElicitationRequest as CoreElicitationRequest;
use codex_protocol::approvals::validate_mcp_elicitation_form_schema;
use codex_protocol::items::McpToolCallError as CoreMcpToolCallError;
use codex_protocol::mcp::CallToolResult as CoreMcpCallToolResult;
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

v2_enum_from_core!(
    pub enum McpAuthStatus from codex_protocol::protocol::McpAuthStatus {
        Unsupported,
        NotLoggedIn,
        BearerToken,
        OAuth
    }
);

v2_enum_from_core!(
    pub enum McpServerStartupFailureReason from codex_protocol::protocol::McpStartupFailureReason {
        ReauthenticationRequired
    }
);

/// Limit the number of MCP servers contacted by a single inventory request.
pub const MCP_STATUS_MAX_PAGE_SIZE: u32 = 100;

/// Bound explicit OAuth login to a finite, portable callback lifetime.
pub const MCP_OAUTH_MAX_TIMEOUT_SECS: i64 = 24 * 60 * 60;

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
    /// Defaults to `Full` for compatibility. Use `toolsAndAuthOnly` if resources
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
    ToolsAndAuthOnly,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStatus {
    pub name: String,
    pub server_info: Option<McpServerInfo>,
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
    /// When `authError` is present, this value is a compatibility fallback, not a confirmed status.
    pub auth_status: McpAuthStatus,
    /// Nonfatal auth check failure; the status could not be determined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub auth_error: Option<String>,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerToolCallParams {
    pub thread_id: String,
    pub server: String,
    pub tool: String,
    /// Arguments for the selected tool. Omitted and null mean no arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub arguments: Option<BTreeMap<String, JsonValue>>,
    /// Extensible request metadata. Omitted and null mean no custom metadata.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub meta: Option<BTreeMap<String, JsonValue>>,
}

/// Content accepted from an MCP server by the tool-call transport. Additional
/// object fields remain permitted, with provider extensions carried in `_meta`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum McpToolContentBlock {
    Text {
        text: String,
        #[serde(flatten)]
        attributes: McpToolContentAttributes,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(flatten)]
        attributes: McpToolContentAttributes,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(flatten)]
        attributes: McpToolContentAttributes,
    },
    Resource {
        resource: McpResourceContent,
        #[serde(flatten)]
        attributes: McpToolContentAttributes,
    },
    ResourceLink(McpResource),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub struct McpToolContentAttributes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub annotations: Option<BTreeMap<String, JsonValue>>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub meta: Option<BTreeMap<String, JsonValue>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerToolCallResponse {
    // The live transport already decodes content blocks. Keep the original
    // JSON fields for clients while exporting the block contract.
    #[schemars(with = "Vec<McpToolContentBlock>")]
    #[ts(as = "Vec<McpToolContentBlock>")]
    pub content: Vec<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub structured_content: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub meta: Option<JsonValue>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpToolCallResult {
    /// Thread items may be reconstructed from older rollout records whose MCP
    /// result content was stored as arbitrary JSON. Preserve those records;
    /// the direct tool-call response has a separate live content-block contract.
    pub content: Vec<JsonValue>,
    pub structured_content: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta")]
    #[ts(rename = "_meta")]
    pub meta: Option<JsonValue>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpToolCallError {
    pub message: String,
}

impl From<CoreMcpCallToolResult> for McpServerToolCallResponse {
    fn from(result: CoreMcpCallToolResult) -> Self {
        Self {
            content: result.content,
            structured_content: result.structured_content,
            is_error: result.is_error,
            meta: result.meta,
        }
    }
}

impl From<CoreMcpCallToolResult> for McpToolCallResult {
    fn from(result: CoreMcpCallToolResult) -> Self {
        Self {
            content: result.content,
            structured_content: result.structured_content,
            is_error: result.is_error,
            meta: result.meta,
        }
    }
}

impl From<CoreMcpToolCallError> for McpToolCallError {
    fn from(error: CoreMcpToolCallError) -> Self {
        Self {
            message: error.message,
        }
    }
}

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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerOauthLoginParams {
    pub name: String,
    #[ts(optional = nullable)]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub scopes: Option<Vec<String>>,
    /// OAuth flow lifetime in seconds (0 to 86400). Omission or null means
    /// 300 seconds. Zero means one second; it does not disable the timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = "MCP_OAUTH_MAX_TIMEOUT_SECS"))]
    #[ts(optional = nullable)]
    pub timeout_secs: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerOauthLoginResponse {
    pub authorization_url: String,
    /// Correlates this request with its asynchronous completion; absent on older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub login_id: Option<String>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpToolCallProgressNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub total: Option<f64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerOauthLoginCompletedNotification {
    pub name: String,
    /// Matches the explicit login response; automatic plugin login has no request ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub login_id: Option<String>,
    pub thread_id: Option<String>,
    pub success: bool,
    /// Diagnostic for this attempt's failure; omitted on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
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
    /// Typed reason for the failed state, when known.
    pub failure_reason: Option<McpServerStartupFailureReason>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerStartupFailure {
    pub server: String,
    pub error: String,
    /// Typed reason from this attempt's failed status, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub failure_reason: Option<McpServerStartupFailureReason>,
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

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum McpServerElicitationAction {
    Accept,
    Decline,
    Cancel,
}

impl McpServerElicitationAction {
    pub fn to_core(self) -> codex_protocol::approvals::ElicitationAction {
        match self {
            Self::Accept => codex_protocol::approvals::ElicitationAction::Accept,
            Self::Decline => codex_protocol::approvals::ElicitationAction::Decline,
            Self::Cancel => codex_protocol::approvals::ElicitationAction::Cancel,
        }
    }
}

impl From<McpServerElicitationAction> for rmcp::model::ElicitationAction {
    fn from(value: McpServerElicitationAction) -> Self {
        match value {
            McpServerElicitationAction::Accept => Self::Accept,
            McpServerElicitationAction::Decline => Self::Decline,
            McpServerElicitationAction::Cancel => Self::Cancel,
        }
    }
}

impl From<rmcp::model::ElicitationAction> for McpServerElicitationAction {
    fn from(value: rmcp::model::ElicitationAction) -> Self {
        match value {
            rmcp::model::ElicitationAction::Accept => Self::Accept,
            rmcp::model::ElicitationAction::Decline => Self::Decline,
            rmcp::model::ElicitationAction::Cancel => Self::Cancel,
            // An action this protocol cannot represent is not a user acceptance.
            _ => Self::Cancel,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct McpServerElicitationRequestParams {
    pub thread_id: String,
    /// Active Codex turn when this elicitation was observed, if app-server could correlate one.
    ///
    /// This is nullable because MCP models elicitation as a standalone server-to-client request
    /// identified by the MCP server request id. It may be triggered during a turn, but turn
    /// context is app-server correlation rather than part of the protocol identity of the
    /// elicitation itself.
    pub turn_id: Option<String>,
    pub server_name: String,
    #[serde(flatten)]
    pub request: McpServerElicitationRequest,
    // TODO: When core can correlate an elicitation with an MCP tool call, expose the associated
    // McpToolCall item id here as an optional field. The current core event does not carry that
    // association.
}

/// Typed form schema for MCP `elicitation/create` requests.
///
/// This matches the `requestedSchema` shape from the MCP 2025-11-25
/// `ElicitRequestFormParams` schema.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationSchema {
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    #[ts(optional, rename = "$schema")]
    #[schemars(default, with = "String")]
    pub schema_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "String")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default, with = "String")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationObjectType,
    pub properties: BTreeMap<String, McpElicitationPrimitiveSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, schema_with = "mcp_elicitation_required_schema")]
    pub required: Option<Vec<String>>,
}

fn mcp_elicitation_required_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = generator.subschema_for::<Vec<String>>().into_object();
    schema.array().unique_items = Some(true);
    schema.into()
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum McpElicitationObjectType {
    Object,
}

#[derive(Serialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(export_to = "v2/")]
pub enum McpElicitationPrimitiveSchema {
    Enum(McpElicitationEnumSchema),
    String(McpElicitationStringSchema),
    Number(McpElicitationNumberSchema),
    Boolean(McpElicitationBooleanSchema),
}

impl<'de> Deserialize<'de> for McpElicitationPrimitiveSchema {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Keep the depth-first order and leaf deserializers without buffering
        // the same property again for each nested group of alternatives.
        #[derive(Deserialize)]
        #[serde(
            untagged,
            expecting = "data did not match any variant of untagged enum McpElicitationPrimitiveSchema"
        )]
        enum Primitive {
            UntitledSingle(McpElicitationUntitledSingleSelectEnumSchema),
            TitledSingle(McpElicitationTitledSingleSelectEnumSchema),
            UntitledMulti(McpElicitationUntitledMultiSelectEnumSchema),
            TitledMulti(McpElicitationTitledMultiSelectEnumSchema),
            Legacy(McpElicitationLegacyTitledEnumSchema),
            String(McpElicitationStringSchema),
            Number(McpElicitationNumberSchema),
            Boolean(McpElicitationBooleanSchema),
        }

        use McpElicitationEnumSchema::{Legacy, MultiSelect, SingleSelect};
        use McpElicitationMultiSelectEnumSchema as Multi;
        use McpElicitationSingleSelectEnumSchema as Single;

        Ok(match Primitive::deserialize(deserializer)? {
            Primitive::UntitledSingle(schema) => Self::Enum(SingleSelect(Single::Untitled(schema))),
            Primitive::TitledSingle(schema) => Self::Enum(SingleSelect(Single::Titled(schema))),
            Primitive::UntitledMulti(schema) => Self::Enum(MultiSelect(Multi::Untitled(schema))),
            Primitive::TitledMulti(schema) => Self::Enum(MultiSelect(Multi::Titled(schema))),
            Primitive::Legacy(schema) => Self::Enum(Legacy(schema)),
            Primitive::String(schema) => Self::String(schema),
            Primitive::Number(schema) => Self::Number(schema),
            Primitive::Boolean(schema) => Self::Boolean(schema),
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationStringSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationStringType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u32")]
    pub min_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u32")]
    pub max_length: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "McpElicitationStringFormat")]
    pub format: Option<McpElicitationStringFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub default: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum McpElicitationStringType {
    String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "kebab-case")]
#[ts(rename_all = "kebab-case", export_to = "v2/")]
pub enum McpElicitationStringFormat {
    Email,
    Uri,
    Date,
    DateTime,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationNumberSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationNumberType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    #[schemars(default, with = "serde_json::Number")]
    pub minimum: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    #[schemars(default, with = "serde_json::Number")]
    pub maximum: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    #[schemars(default, with = "serde_json::Number")]
    pub default: Option<serde_json::Number>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum McpElicitationNumberType {
    Number,
    Integer,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationBooleanSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationBooleanType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "bool")]
    pub default: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum McpElicitationBooleanType {
    Boolean,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(export_to = "v2/")]
pub enum McpElicitationEnumSchema {
    SingleSelect(McpElicitationSingleSelectEnumSchema),
    MultiSelect(McpElicitationMultiSelectEnumSchema),
    Legacy(McpElicitationLegacyTitledEnumSchema),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationLegacyTitledEnumSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationStringType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(rename = "enum")]
    #[ts(rename = "enum")]
    pub enum_: Vec<String>,
    #[serde(rename = "enumNames", skip_serializing_if = "Option::is_none")]
    #[ts(optional, rename = "enumNames")]
    #[schemars(default, with = "Vec<String>")]
    pub enum_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub default: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(export_to = "v2/")]
pub enum McpElicitationSingleSelectEnumSchema {
    Untitled(McpElicitationUntitledSingleSelectEnumSchema),
    Titled(McpElicitationTitledSingleSelectEnumSchema),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationUntitledSingleSelectEnumSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationStringType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(rename = "enum")]
    #[ts(rename = "enum")]
    pub enum_: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub default: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationTitledSingleSelectEnumSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationStringType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(rename = "oneOf")]
    #[ts(rename = "oneOf")]
    #[schemars(length(min = 1))]
    pub one_of: Vec<McpElicitationConstOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub default: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(export_to = "v2/")]
pub enum McpElicitationMultiSelectEnumSchema {
    Untitled(McpElicitationUntitledMultiSelectEnumSchema),
    Titled(McpElicitationTitledMultiSelectEnumSchema),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationUntitledMultiSelectEnumSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationArrayType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u64")]
    pub min_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u64")]
    pub max_items: Option<u64>,
    pub items: McpElicitationUntitledEnumItems,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "Vec<String>")]
    pub default: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationTitledMultiSelectEnumSchema {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationArrayType,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "String")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u64")]
    pub min_items: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "u64")]
    pub max_items: Option<u64>,
    pub items: McpElicitationTitledEnumItems,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(default, with = "Vec<String>")]
    pub default: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum McpElicitationArrayType {
    Array,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationUntitledEnumItems {
    #[serde(rename = "type")]
    #[ts(rename = "type")]
    pub type_: McpElicitationStringType,
    #[serde(rename = "enum")]
    #[ts(rename = "enum")]
    pub enum_: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(export_to = "v2/")]
#[serde(untagged)]
pub enum McpElicitationTitledEnumItems {
    AnyOf {
        #[serde(rename = "anyOf")]
        #[ts(rename = "anyOf")]
        #[schemars(length(min = 1))]
        any_of: Vec<McpElicitationConstOption>,
    },
    OneOf {
        #[serde(rename = "oneOf")]
        #[ts(rename = "oneOf")]
        #[schemars(length(min = 1))]
        one_of: Vec<McpElicitationConstOption>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct McpElicitationConstOption {
    #[serde(rename = "const")]
    #[ts(rename = "const")]
    pub const_: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "mode", rename_all = "camelCase")]
#[ts(tag = "mode")]
#[ts(export_to = "v2/")]
pub enum McpServerElicitationRequest {
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Form {
        #[serde(rename = "_meta")]
        #[ts(rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        #[serde(deserialize_with = "deserialize_mcp_elicitation_form_schema")]
        requested_schema: McpElicitationSchema,
    },
    #[serde(rename = "openai/form", rename_all = "camelCase")]
    #[ts(rename = "openai/form", rename_all = "camelCase")]
    OpenAiForm {
        #[serde(rename = "_meta")]
        #[ts(rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        requested_schema: JsonValue,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Url {
        #[serde(rename = "_meta")]
        #[ts(rename = "_meta")]
        meta: Option<JsonValue>,
        message: String,
        url: String,
        elicitation_id: String,
    },
}

fn deserialize_mcp_elicitation_form_schema<'de, D>(
    deserializer: D,
) -> Result<McpElicitationSchema, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let schema = JsonValue::deserialize(deserializer)?;
    parse_mcp_elicitation_form_schema(schema).map_err(serde::de::Error::custom)
}

fn parse_mcp_elicitation_form_schema(
    schema: JsonValue,
) -> Result<McpElicitationSchema, serde_json::Error> {
    validate_mcp_elicitation_form_schema(&schema)
        .map_err(<serde_json::Error as serde::de::Error>::custom)?;
    serde_json::from_value(schema)
}

impl TryFrom<CoreElicitationRequest> for McpServerElicitationRequest {
    type Error = serde_json::Error;

    fn try_from(value: CoreElicitationRequest) -> Result<Self, Self::Error> {
        match value {
            CoreElicitationRequest::Form {
                meta,
                message,
                requested_schema,
            } => Ok(Self::Form {
                meta,
                message,
                requested_schema: parse_mcp_elicitation_form_schema(requested_schema)?,
            }),
            CoreElicitationRequest::OpenAiForm {
                meta,
                message,
                requested_schema,
            } => Ok(Self::OpenAiForm {
                meta,
                message,
                requested_schema,
            }),
            CoreElicitationRequest::Url {
                meta,
                message,
                url,
                elicitation_id,
            } => Ok(Self::Url {
                meta,
                message,
                url,
                elicitation_id,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, TS)]
#[ts(export_to = "v2/")]
pub struct McpServerElicitationRequestResponse {
    pub action: McpServerElicitationAction,
    /// Accepted MCP forms return an object matching the originating requestedSchema.
    /// The opt-in openai/form extension can return any JSON. Omit or set to null
    /// on decline, cancellation, or MCP URL-mode acceptance.
    #[ts(optional = nullable)]
    pub content: Option<JsonValue>,
    /// MCP result metadata is an object whose values may be any JSON.
    /// The opt-in openai/form extension may return opaque JSON metadata.
    #[ts(rename = "_meta", optional = nullable)]
    pub meta: Option<JsonValue>,
}

// The response does not include the originating request's mode. The shared
// wire shape includes the openai/form extension; mode-specific checks use the
// pending request at the accepting boundary.
#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "McpServerElicitationRequestResponse")]
struct McpServerElicitationResponseWire {
    action: McpServerElicitationAction,
    /// Accepted MCP forms return an object matching the originating requestedSchema.
    /// The opt-in openai/form extension can return any JSON. Omit or set to null
    /// on decline, cancellation, or MCP URL-mode acceptance.
    content: Option<JsonValue>,
    /// MCP result metadata is an object whose values may be any JSON.
    /// The opt-in openai/form extension may return opaque JSON metadata.
    #[serde(rename = "_meta")]
    meta: Option<JsonValue>,
}

impl McpServerElicitationRequestResponse {
    fn validate_wire_shape(&self) -> Result<(), &'static str> {
        if self.action != McpServerElicitationAction::Accept
            && self.content.as_ref().is_some_and(|value| !value.is_null())
        {
            return Err("MCP elicitation content is only allowed on acceptance");
        }
        Ok(())
    }
}

impl Serialize for McpServerElicitationRequestResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        self.validate_wire_shape().map_err(serde::ser::Error::custom)?;
        let mut response = serializer.serialize_struct("McpServerElicitationRequestResponse", 3)?;
        response.serialize_field("action", &self.action)?;
        response.serialize_field("content", &self.content)?;
        response.serialize_field("_meta", &self.meta)?;
        response.end()
    }
}

impl<'de> Deserialize<'de> for McpServerElicitationRequestResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = McpServerElicitationResponseWire::deserialize(deserializer)?;
        let response = Self {
            action: wire.action,
            content: wire.content,
            meta: wire.meta,
        };
        response
            .validate_wire_shape()
            .map_err(serde::de::Error::custom)?;
        Ok(response)
    }
}

impl JsonSchema for McpServerElicitationRequestResponse {
    fn schema_name() -> String {
        McpServerElicitationResponseWire::schema_name()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        use schemars::schema::InstanceType;
        use schemars::schema::SchemaObject;

        let mut schema = McpServerElicitationResponseWire::json_schema(generator).into_object();
        let mut not_accepted = SchemaObject::default();
        not_accepted.object().properties.insert(
            "action".into(),
            SchemaObject {
                enum_values: Some(vec!["decline".into(), "cancel".into()]),
                ..Default::default()
            }
            .into(),
        );
        let mut no_content = SchemaObject::default();
        no_content.object().properties.insert(
            "content".into(),
            SchemaObject {
                instance_type: Some(InstanceType::Null.into()),
                ..Default::default()
            }
            .into(),
        );
        let condition = schema.subschemas();
        condition.if_schema = Some(Box::new(not_accepted.into()));
        condition.then_schema = Some(Box::new(no_content.into()));
        schema.into()
    }
}

impl From<McpServerElicitationRequestResponse> for rmcp::model::ElicitResult {
    /// This typed MCP result can preserve only object metadata. The opt-in
    /// openai/form response uses its own serializer for opaque metadata.
    fn from(value: McpServerElicitationRequestResponse) -> Self {
        let mut result = Self::new(value.action.into());
        result.content = value.content;
        result.meta = value.meta.and_then(|meta| match meta {
            JsonValue::Object(meta) => Some(rmcp::model::MetaObject(meta)),
            _ => None,
        });
        result
    }
}

impl From<rmcp::model::ElicitResult> for McpServerElicitationRequestResponse {
    fn from(value: rmcp::model::ElicitResult) -> Self {
        Self {
            action: value.action.into(),
            content: value.content,
            meta: value.meta.map(|meta| JsonValue::Object(meta.0)),
        }
    }
}
