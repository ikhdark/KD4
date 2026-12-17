//! Types used when representing Model Context Protocol (MCP) values inside the
//! Codex protocol.
//!
//! We intentionally keep these types TS/JSON-schema friendly (via `ts-rs` and
//! `schemars`) so they can be embedded in Codex's own protocol structures.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;
use serde::de::Error as _;
use serde_json::Value;
use ts_rs::TS;

use crate::schema_validation::check_input_schema;

const TOOL_CALL_THREAD_ID_META_KEY: &str = "threadId";
const TOOL_CALL_PROGRESS_TOKEN_META_KEY: &str = "progressToken";
const TOOL_CALL_PROGRESS_TOKEN_PREFIX: &str = "codex-mcp-progress:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallProgressToken {
    turn_id: String,
    item_id: String,
}

/// Adds the Codex thread identifier to object-valued MCP tool metadata.
///
/// Non-object metadata is preserved because MCP permits provider-specific
/// values that Codex must not rewrite.
pub fn with_tool_call_thread_id_meta(
    meta: Option<serde_json::Value>,
    thread_id: &str,
) -> Option<serde_json::Value> {
    match meta {
        Some(serde_json::Value::Object(mut map)) => {
            map.insert(
                TOOL_CALL_THREAD_ID_META_KEY.to_string(),
                serde_json::Value::String(thread_id.to_string()),
            );
            Some(serde_json::Value::Object(map))
        }
        None => Some(serde_json::json!({"threadId": thread_id})),
        other => other,
    }
}

/// Adds an opaque MCP progress token that can be correlated back to one Codex
/// turn item when a server echoes it in `notifications/progress`.
pub fn with_tool_call_progress_token_meta(
    meta: Option<serde_json::Value>,
    turn_id: &str,
    item_id: &str,
) -> Option<serde_json::Value> {
    let token = ToolCallProgressToken {
        turn_id: turn_id.to_string(),
        item_id: item_id.to_string(),
    };
    let Ok(token) = serde_json::to_string(&token) else {
        return meta;
    };
    match meta {
        Some(serde_json::Value::Object(mut map)) => {
            map.insert(
                TOOL_CALL_PROGRESS_TOKEN_META_KEY.to_string(),
                serde_json::Value::String(format!("{TOOL_CALL_PROGRESS_TOKEN_PREFIX}{token}")),
            );
            Some(serde_json::Value::Object(map))
        }
        None => Some(serde_json::json!({
            (TOOL_CALL_PROGRESS_TOKEN_META_KEY):
                format!("{TOOL_CALL_PROGRESS_TOKEN_PREFIX}{token}")
        })),
        other => other,
    }
}

/// Decodes a progress token previously created by
/// [`with_tool_call_progress_token_meta`]. Provider-owned tokens are ignored.
pub fn decode_tool_call_progress_token(token: &str) -> Option<(String, String)> {
    let encoded = token.strip_prefix(TOOL_CALL_PROGRESS_TOKEN_PREFIX)?;
    let token: ToolCallProgressToken = serde_json::from_str(encoded).ok()?;
    Some((token.turn_id, token.item_id))
}

/// ID of a request, which can be either a string or an integer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    #[ts(type = "number")]
    Integer(i64),
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestId::String(s) => f.write_str(s),
            RequestId::Integer(i) => i.fmt(f),
        }
    }
}

// Describe the known fields without closing these objects to provider extensions.
// Keep the public values as JSON so conversions retain those extensions verbatim.
// These private types are also used to check the raw JSON adapters below.
#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct McpIcon {
    src: String,
    mime_type: Option<String>,
    sizes: Option<Vec<String>>,
    theme: Option<McpIconTheme>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum McpIconTheme {
    Light,
    Dark,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct McpToolAnnotations {
    title: Option<String>,
    read_only_hint: Option<bool>,
    destructive_hint: Option<bool>,
    idempotent_hint: Option<bool>,
    open_world_hint: Option<bool>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct McpResourceAnnotations {
    audience: Option<Vec<McpAudience>>,
    priority: Option<f64>,
    last_modified: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum McpAudience {
    User,
    Assistant,
}

type McpMetadata = BTreeMap<String, Value>;

struct EmbeddedToolSchema;

impl JsonSchema for EmbeddedToolSchema {
    fn schema_name() -> String {
        "EmbeddedToolSchema".to_string()
    }

    fn is_referenceable() -> bool {
        false
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        // Only express common structure here, not the enclosing schema's dialect.
        // The actual meta-schema check belongs to MCP conversion.
        serde_json::from_value(serde_json::json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "$schema": { "type": "string" },
                        "type": {
                            "anyOf": [
                                { "type": "string" },
                                { "type": "array", "items": { "type": "string" } }
                            ]
                        }
                    }
                },
                { "type": "boolean" }
            ]
        }))
        .unwrap_or_else(|error| panic!("embedded MCP tool schema shape must be a valid schema: {error:?}"))
    }
}

const URI_FORMAT: &str = "uri";
const URI_TEMPLATE_FORMAT: &str = "uri-template";

fn resource_uri_schema(generator: &mut SchemaGenerator) -> Schema {
    formatted_string_schema(generator, URI_FORMAT)
}

fn resource_uri_template_schema(generator: &mut SchemaGenerator) -> Schema {
    formatted_string_schema(generator, URI_TEMPLATE_FORMAT)
}

fn formatted_string_schema(generator: &mut SchemaGenerator, format: &str) -> Schema {
    Schema::Object(SchemaObject {
        format: Some(format.to_string()),
        ..String::json_schema(generator).into_object()
    })
}

/// Presentation metadata advertised by an initialized MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: String,
    pub description: Option<String>,
    #[schemars(with = "Option<Vec<McpIcon>>")]
    pub icons: Option<Vec<serde_json::Value>>,
    pub website_url: Option<String>,
}

/// Definition for a tool the client can call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[schemars(with = "EmbeddedToolSchema")]
    pub input_schema: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<EmbeddedToolSchema>")]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpToolAnnotations>")]
    pub annotations: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<Vec<McpIcon>>")]
    pub icons: Option<Vec<serde_json::Value>>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpMetadata>")]
    pub meta: Option<serde_json::Value>,
}

/// A known resource that the server is capable of reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpResourceAnnotations>")]
    pub annotations: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mime_type: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[schemars(schema_with = "resource_uri_schema")]
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<Vec<McpIcon>>")]
    pub icons: Option<Vec<serde_json::Value>>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpMetadata>")]
    pub meta: Option<serde_json::Value>,
}

/// Contents returned when reading a resource from an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum ResourceContent {
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Text {
        /// The URI of this resource.
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        mime_type: Option<String>,
        text: String,
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<McpMetadata>")]
        #[schemars(with = "Option<McpMetadata>")]
        meta: Option<serde_json::Value>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Blob {
        /// The URI of this resource.
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        mime_type: Option<String>,
        blob: String,
        #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<McpMetadata>")]
        #[schemars(with = "Option<McpMetadata>")]
        meta: Option<serde_json::Value>,
    },
}

/// A template description for resources available on the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpResourceAnnotations>")]
    pub annotations: Option<serde_json::Value>,
    #[schemars(schema_with = "resource_uri_template_schema")]
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<Vec<McpIcon>>")]
    pub icons: Option<Vec<serde_json::Value>>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[schemars(with = "Option<McpMetadata>")]
    pub meta: Option<serde_json::Value>,
}

/// The server's response to a tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    pub content: Vec<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_structured_content",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub structured_content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub meta: Option<serde_json::Value>,
}

/// The field is optional, but a present null is a valid tool result.
pub fn deserialize_structured_content<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Match JSON regardless of formatting and object order, but never treat a
/// last-key-wins parse as proof that the original text was redundant.
pub fn is_structured_content_mirror(text: &str, structured: &Value) -> bool {
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    if parsed != *structured {
        return false;
    }

    fn members(value: &Value) -> usize {
        match value {
            Value::Object(map) => map.len() + map.values().map(members).sum::<usize>(),
            Value::Array(items) => items.iter().map(members).sum(),
            _ => 0,
        }
    }

    // In validated JSON every colon outside strings introduces one member.
    // Count before key collapse, including nested and escaped duplicate keys.
    let mut bytes = text.bytes();
    let mut quoted = false;
    let mut count = 0;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if quoted => {
                let _ = bytes.next();
            }
            b'"' => quoted = !quoted,
            b':' if !quoted => count += 1,
            _ => {}
        }
    }
    count == members(&parsed)
}

// === Adapter helpers ===
//
// These types and conversions intentionally live in `codex-protocol` so other crates can convert
// “wire-shaped” MCP JSON (typically coming from rmcp model structs serialized with serde) into our
// TS/JsonSchema-friendly protocol types without depending on `mcp-types`.

fn deserialize_lossy_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        Some(number) => {
            if let Some(v) = number.as_i64() {
                Ok(Some(v))
            } else if let Some(v) = number.as_u64() {
                Ok(i64::try_from(v).ok())
            } else {
                Ok(None)
            }
        }
        None => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSerde {
    #[serde(default)]
    annotations: Option<serde_json::Value>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "mimeType", default)]
    mime_type: Option<String>,
    name: String,
    #[serde(default, deserialize_with = "deserialize_lossy_opt_i64")]
    size: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    uri: String,
    #[serde(default)]
    icons: Option<Vec<serde_json::Value>>,
    #[serde(rename = "_meta", default)]
    meta: Option<serde_json::Value>,
}

impl From<ResourceSerde> for Resource {
    fn from(value: ResourceSerde) -> Self {
        let ResourceSerde {
            annotations,
            description,
            mime_type,
            name,
            size,
            title,
            uri,
            icons,
            meta,
        } = value;
        Self {
            annotations,
            description,
            mime_type,
            name,
            size,
            title,
            uri,
            icons,
            meta,
        }
    }
}

fn require_mcp_object(field: &str, value: &Value) -> Result<(), serde_json::Error> {
    if value.is_object() {
        Ok(())
    } else {
        Err(serde_json::Error::custom(format!("{field} must be an object")))
    }
}

fn validate_optional_mcp_object<'a, T: Deserialize<'a>>(
    field: &str,
    value: Option<&'a Value>,
) -> Result<(), serde_json::Error> {
    if let Some(value) = value {
        require_mcp_object(field, value)?;
        T::deserialize(value)
            .map_err(|error| serde_json::Error::custom(format!("{field}: {error}")))?;
    }
    Ok(())
}

fn validate_meta(meta: Option<&Value>) -> Result<(), serde_json::Error> {
    meta.map_or(Ok(()), |meta| require_mcp_object("_meta", meta))
}

fn validate_icons(icons: Option<&[Value]>) -> Result<(), serde_json::Error> {
    for icon in icons.unwrap_or_default() {
        validate_optional_mcp_object::<McpIcon>("icons", Some(icon))?;
    }
    Ok(())
}

fn validate_tool_schema(
    field: &str,
    schema: &Value,
    normalize_input_properties: bool,
) -> Result<(), serde_json::Error> {
    check_input_schema(schema)
        .map_err(|error| serde_json::Error::custom(format!("{field}: {error}")))?;
    if jsonschema::Draft::default().detect(schema) == jsonschema::Draft::Unknown {
        // Only bundled meta-schemas are supported. Never retrieve an advertised $schema.
        return Err(serde_json::Error::custom(format!(
            "{field} declares an unsupported JSON Schema dialect"
        )));
    }
    let mut schema = Cow::Borrowed(schema);
    if normalize_input_properties
        && let Some(object) = schema.as_object()
        && object.get("properties").is_some_and(Value::is_null)
    {
        // Keep the lazy MCP invocation validator's root input compatibility.
        let mut object = object.clone();
        object.insert("properties".to_string(), Value::Object(serde_json::Map::new()));
        schema = Cow::Owned(Value::Object(object));
    }
    // Meta-validation checks the document, not its referenced schemas. Leave
    // compilation and local-reference resolution to the lazy call validator.
    jsonschema::meta::validate(&schema).map_err(|error| {
        serde_json::Error::custom(format!(
            "{field} is not a valid JSON Schema at {:?}",
            error.instance_path().as_str(),
        ))
    })
}

fn identifier_validator(format: &str) -> jsonschema::Validator {
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .should_validate_formats(true)
        .build(&serde_json::json!({ "type": "string", "format": format }))
        .unwrap_or_else(|error| panic!("MCP resource identifier format must be valid: {error:?}"))
}

fn validate_identifier(
    value: &str,
    field: &str,
    validator: &jsonschema::Validator,
) -> Result<(), serde_json::Error> {
    if validator.is_valid(&Value::String(value.to_string())) {
        Ok(())
    } else {
        Err(serde_json::Error::custom(format!("invalid MCP {field}")))
    }
}

impl Tool {
    pub fn from_mcp_value(value: Value) -> Result<Self, serde_json::Error> {
        let tool: Self = serde_json::from_value(value)?;
        tool.validate_mcp()?;
        Ok(tool)
    }

    pub fn validate_mcp(&self) -> Result<(), serde_json::Error> {
        validate_tool_schema(
            "inputSchema",
            &self.input_schema,
            /*normalize_input_properties*/ true,
        )?;
        if let Some(schema) = &self.output_schema {
            validate_tool_schema("outputSchema", schema, /*normalize_input_properties*/ false)?;
        }
        validate_optional_mcp_object::<McpToolAnnotations>(
            "annotations",
            self.annotations.as_ref(),
        )?;
        validate_meta(self.meta.as_ref())?;
        validate_icons(self.icons.as_deref())
    }
}

impl Resource {
    pub fn from_mcp_value(value: Value) -> Result<Self, serde_json::Error> {
        let resource: Self = serde_json::from_value::<ResourceSerde>(value)?.into();
        Self::validate_uri(&resource.uri)?;
        validate_optional_mcp_object::<McpResourceAnnotations>(
            "annotations",
            resource.annotations.as_ref(),
        )?;
        validate_meta(resource.meta.as_ref())?;
        validate_icons(resource.icons.as_deref())?;
        Ok(resource)
    }

    /// Check an MCP resource identifier without normalizing its spelling or restricting its scheme.
    pub fn validate_uri(uri: &str) -> Result<(), serde_json::Error> {
        static VALIDATOR: LazyLock<jsonschema::Validator> =
            LazyLock::new(|| identifier_validator(URI_FORMAT));
        validate_identifier(uri, "resource URI", &VALIDATOR)
    }
}

impl ResourceTemplate {
    pub fn from_mcp_value(value: Value) -> Result<Self, serde_json::Error> {
        let template: Self = serde_json::from_value(value)?;
        template.validate_mcp()?;
        Ok(template)
    }

    pub fn validate_mcp(&self) -> Result<(), serde_json::Error> {
        static VALIDATOR: LazyLock<jsonschema::Validator> =
            LazyLock::new(|| identifier_validator(URI_TEMPLATE_FORMAT));

        validate_identifier(&self.uri_template, "resource URI template", &VALIDATOR)?;
        validate_optional_mcp_object::<McpResourceAnnotations>(
            "annotations",
            self.annotations.as_ref(),
        )?;
        validate_meta(self.meta.as_ref())?;
        validate_icons(self.icons.as_deref())
    }
}
