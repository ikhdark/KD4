//! Shares immutable output schema storage and materializes private JSON for consumers.

use crate::mcp_call_tool_result_output_schema;
use serde_json::Map;
use serde_json::Value;
use std::sync::Arc;

/// Immutable output schema that shares an MCP tool's structured result schema
/// until a consumer needs the complete call-result envelope.
#[derive(Debug, Clone)]
pub struct ToolOutputSchema(OutputSchemaStorage);

#[derive(Debug, Clone)]
enum OutputSchemaStorage {
    Json(Arc<Value>),
    McpCallToolResult(Option<Arc<Map<String, Value>>>),
}

impl ToolOutputSchema {
    /// Borrow a stable, bounded prefix of result field names without materializing
    /// an MCP envelope or cloning JSON. Output evidence never authorizes a call.
    pub(crate) fn search_field_names(
        &self,
        limit: usize,
        max_name_bytes: usize,
    ) -> impl Iterator<Item = &str> {
        let properties = match &self.0 {
            OutputSchemaStorage::Json(schema) => {
                if schema
                    .get(codex_code_mode_protocol::MCP_RESULT_SCHEMA_MARKER)
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    schema
                        .get("properties")
                        .and_then(|properties| properties.get("structuredContent"))
                        .and_then(|content| content.get("properties"))
                } else {
                    schema.get("properties")
                }
            }
            OutputSchemaStorage::McpCallToolResult(schema) => {
                schema.as_ref().and_then(|schema| schema.get("properties"))
            }
        };
        let Some(properties) = properties.and_then(Value::as_object) else {
            return Vec::new().into_iter();
        };
        let names = properties
            .keys()
            .map(String::as_str)
            .filter(move |name| name.len() <= max_name_bytes && !name.trim().is_empty());
        if matches!(&self.0, OutputSchemaStorage::Json(_)) {
            // This storage already canonicalizes maps at construction.
            return names.take(limit).collect::<Vec<_>>().into_iter();
        }
        // Keep only the first `limit` lexical names without cloning the raw MCP
        // schema or retaining an unbounded list of keys.
        let mut prefix = std::collections::BTreeSet::new();
        for name in names {
            prefix.insert(name);
            if prefix.len() > limit {
                let _ = prefix.pop_last();
            }
        }
        prefix.into_iter().collect::<Vec<_>>().into_iter()
    }

    pub(crate) fn from_mcp_output_schema(
        structured_content: Option<Arc<Map<String, Value>>>,
    ) -> Self {
        Self(OutputSchemaStorage::McpCallToolResult(structured_content))
    }

    /// Materialize the schema for consumers that traverse JSON values.
    pub fn to_value(&self) -> Value {
        match &self.0 {
            OutputSchemaStorage::Json(schema) => schema.as_ref().clone(),
            OutputSchemaStorage::McpCallToolResult(structured_content) => {
                crate::json_schema::canonical_schema(mcp_call_tool_result_output_schema(
                    Value::Object(structured_content.as_deref().cloned().unwrap_or_default()),
                ))
            }
        }
    }

    /// Consume the schema, reusing uniquely owned JSON and cloning shared storage.
    pub fn into_value(self) -> Value {
        match self.0 {
            OutputSchemaStorage::Json(schema) => Arc::unwrap_or_clone(schema),
            OutputSchemaStorage::McpCallToolResult(structured_content) => {
                crate::json_schema::canonical_schema(mcp_call_tool_result_output_schema(
                    Value::Object(structured_content.map(Arc::unwrap_or_clone).unwrap_or_default()),
                ))
            }
        }
    }
}

impl From<Value> for ToolOutputSchema {
    fn from(value: Value) -> Self {
        Self(OutputSchemaStorage::Json(Arc::new(
            crate::json_schema::canonical_schema(value),
        )))
    }
}

impl PartialEq for ToolOutputSchema {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::Json(right)) => left == right,
            (
                OutputSchemaStorage::McpCallToolResult(left),
                OutputSchemaStorage::McpCallToolResult(right),
            ) => match (left, right) {
                // Lazy schemas keep the producer's ordering, but materialized
                // schemas canonicalize set-valued keywords. Equality must not
                // depend on storage representation (or violate transitivity).
                (Some(left), Some(right)) => left == right || self.to_value() == other.to_value(),
                (None, None) => true,
                (Some(schema), None) | (None, Some(schema)) => schema.is_empty(),
            },
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::McpCallToolResult(_)) => {
                left.as_ref() == &other.to_value()
            }
            (OutputSchemaStorage::McpCallToolResult(_), OutputSchemaStorage::Json(right)) => {
                &self.to_value() == right.as_ref()
            }
        }
    }
}
