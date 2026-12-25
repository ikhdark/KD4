//! Owns the client's answer to an MCP elicitation.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use ts_rs::TS;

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
        use crate::protocol::serde_helpers::property_if_present;
        use crate::protocol::serde_helpers::typed_schema;
        use schemars::schema::InstanceType;
        use schemars::schema::SchemaObject;

        let mut schema = McpServerElicitationResponseWire::json_schema(generator).into_object();
        let not_accepted = SchemaObject {
            enum_values: Some(vec![
                serde_json::json!(McpServerElicitationAction::Decline),
                serde_json::json!(McpServerElicitationAction::Cancel),
            ]),
            ..Default::default()
        };
        let condition = schema.subschemas();
        condition.if_schema = Some(Box::new(property_if_present("action", not_accepted).into()));
        condition.then_schema = Some(Box::new(
            property_if_present("content", typed_schema(InstanceType::Null)).into(),
        ));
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
