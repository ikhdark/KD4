//! The elicitation request sent to a client.

mod form_schema;
mod response;

use codex_protocol::approvals::ElicitationRequest as CoreElicitationRequest;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use ts_rs::TS;
pub use form_schema::McpElicitationArrayType;
pub use form_schema::McpElicitationBooleanSchema;
pub use form_schema::McpElicitationBooleanType;
pub use form_schema::McpElicitationConstOption;
pub use form_schema::McpElicitationEnumSchema;
pub use form_schema::McpElicitationLegacyTitledEnumSchema;
pub use form_schema::McpElicitationMultiSelectEnumSchema;
pub use form_schema::McpElicitationNumberSchema;
pub use form_schema::McpElicitationNumberType;
pub use form_schema::McpElicitationObjectType;
pub use form_schema::McpElicitationPrimitiveSchema;
pub use form_schema::McpElicitationSchema;
pub use form_schema::McpElicitationSingleSelectEnumSchema;
pub use form_schema::McpElicitationStringFormat;
pub use form_schema::McpElicitationStringSchema;
pub use form_schema::McpElicitationStringType;
pub use form_schema::McpElicitationTitledEnumItems;
pub use form_schema::McpElicitationTitledMultiSelectEnumSchema;
pub use form_schema::McpElicitationTitledSingleSelectEnumSchema;
pub use form_schema::McpElicitationUntitledEnumItems;
pub use form_schema::McpElicitationUntitledMultiSelectEnumSchema;
pub use form_schema::McpElicitationUntitledSingleSelectEnumSchema;
pub use response::McpServerElicitationAction;
pub use response::McpServerElicitationRequestResponse;
use form_schema::deserialize_mcp_elicitation_form_schema;
use form_schema::parse_mcp_elicitation_form_schema;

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
