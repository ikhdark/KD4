//! Checks an MCP server's values before Codex admits them.

use std::borrow::Cow;
use std::sync::LazyLock;

use serde::Deserialize;
use serde::de::Error as _;
use serde_json::Value;

use crate::schema_validation::check_input_schema;
use super::McpIcon;
use super::McpResourceAnnotations;
use super::McpToolAnnotations;
use super::Resource;
use super::ResourceSerde;
use super::ResourceTemplate;
use super::Tool;
use super::URI_FORMAT;
use super::URI_TEMPLATE_FORMAT;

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
