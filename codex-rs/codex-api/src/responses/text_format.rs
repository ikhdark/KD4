//! Owns the text controls of a request, including canonical output schemas.

use std::sync::Arc;

use codex_protocol::config_types::Verbosity as VerbosityConfig;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormatType {
    #[default]
    JsonSchema,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextFormat {
    /// Format type used by the OpenAI text controls.
    pub r#type: TextFormatType,
    /// When true, the server is expected to strictly validate responses.
    pub strict: bool,
    /// JSON schema for the desired output.
    pub schema: Arc<Value>,
    /// Friendly name for the format, used in telemetry/debugging.
    pub name: String,
}

/// Controls the `text` field for the Responses API, combining verbosity and
/// optional JSON schema output formatting.
#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<OpenAiVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiVerbosity {
    Low,
    #[default]
    Medium,
    High,
}

impl From<VerbosityConfig> for OpenAiVerbosity {
    fn from(v: VerbosityConfig) -> Self {
        match v {
            VerbosityConfig::Low => OpenAiVerbosity::Low,
            VerbosityConfig::Medium => OpenAiVerbosity::Medium,
            VerbosityConfig::High => OpenAiVerbosity::High,
        }
    }
}

// Canonicalize schema syntax, not arbitrary JSON. In particular the order
// inside "properties" controls Structured Outputs field order.
fn canonicalize_output_schema(schema: &mut Value) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    fields.sort_keys();
    for (keyword, value) in fields {
        match keyword.as_str() {
            "required" => sort_schema_string_set(value, /* schema_types */ false),
            "type" => sort_schema_string_set(value, /* schema_types */ true),
            "properties" | "patternProperties" | "dependentSchemas" | "$defs" | "definitions" => {
                if let Some(children) = value.as_object_mut() {
                    if matches!(keyword.as_str(), "$defs" | "definitions") {
                        children.sort_keys();
                    }
                    for child in children.values_mut() {
                        canonicalize_output_schema(child);
                    }
                }
            }
            "dependentRequired" | "dependencies" => {
                if let Some(entries) = value.as_object_mut() {
                    entries.sort_keys();
                    for dependency in entries.values_mut() {
                        if dependency.is_array() {
                            sort_schema_string_set(dependency, /* schema_types */ false);
                        } else if keyword == "dependencies" {
                            canonicalize_output_schema(dependency);
                        }
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" if value.is_array() => {
                if let Some(children) = value.as_array_mut() {
                    for child in children {
                        canonicalize_output_schema(child);
                    }
                }
            }
            "items" | "additionalItems" | "additionalProperties" | "contains" | "if" | "then"
            | "else" | "not" | "propertyNames" | "unevaluatedItems" | "unevaluatedProperties" => {
                canonicalize_output_schema(value);
            }
            _ => {}
        }
    }
}

fn sort_schema_string_set(value: &mut Value, schema_types: bool) {
    let Some(values) = value.as_array_mut() else {
        return;
    };
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    // Do not repair malformed arrays or reinterpret literal/default data.
    if values.iter().all(|value| {
        value.as_str().is_some_and(|name| {
            (!schema_types
                || matches!(
                    name,
                    "array" | "boolean" | "integer" | "null" | "number" | "object" | "string"
                ))
                && seen.insert(name)
        })
    }) {
        values.sort_unstable_by(|left, right| left.as_str().cmp(&right.as_str()));
    }
}

pub fn create_text_param_for_request(
    verbosity: Option<VerbosityConfig>,
    output_schema: &Option<Value>,
    output_schema_strict: bool,
) -> Option<TextControls> {
    if verbosity.is_none() && output_schema.is_none() {
        return None;
    }

    Some(TextControls {
        verbosity: verbosity.map(std::convert::Into::into),
        format: output_schema.as_ref().map(|schema| {
            let mut schema = schema.clone();
            canonicalize_output_schema(&mut schema);
            TextFormat {
                r#type: TextFormatType::JsonSchema,
                strict: output_schema_strict,
                schema: Arc::new(schema),
                name: "codex_output_schema".to_string(),
            }
        }),
    })
}
