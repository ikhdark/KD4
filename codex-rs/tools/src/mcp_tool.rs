//! Conversion of an MCP tool declaration, including the guidance for a lossy input schema.

mod result_schema;

use crate::ToolDefinition;
use crate::ToolOutputSchema;
use crate::json_schema::parse_mcp_input_schema;
use serde_json::Value as JsonValue;
pub use result_schema::mcp_call_tool_result_output_schema;

#[tracing::instrument(level = "debug", skip(tool), fields(tool_name = %tool.name))]
pub fn parse_mcp_tool(tool: &rmcp::model::Tool) -> Result<ToolDefinition, serde_json::Error> {
    let mut serialized_input_schema = serde_json::Value::Object(tool.input_schema.as_ref().clone());

    // OpenAI models mandate the "properties" field in the schema. Some MCP
    // servers omit it (or set it to null), so we insert an empty object to
    // match the behavior of the Agents SDK.
    if let serde_json::Value::Object(obj) = &mut serialized_input_schema
        && obj.get("properties").is_none_or(serde_json::Value::is_null)
    {
        obj.insert(
            "properties".to_string(),
            serde_json::Value::Object(serde_json::Map::new()),
        );
    }

    let (input_schema, lossy) = parse_mcp_input_schema(&serialized_input_schema)?;
    let mut description: String = tool.description.clone().map(Into::into).unwrap_or_default();
    if lossy {
        append_original_schema_guidance(&mut description, serialized_input_schema, &input_schema);
    }
    Ok(ToolDefinition {
        name: tool.name.to_string(),
        description,
        input_schema,
        output_schema: Some(ToolOutputSchema::from_mcp_output_schema(
            tool.output_schema.clone(),
        )),
        defer_loading: false,
    })
}

/// The native declaration still supplies every authoritative restriction, but
/// does not need a second copy of unchanged parameters. Code Mode and runtime
/// validation independently retain the original schema from the MCP handler.
fn append_original_schema_guidance(
    description: &mut String,
    original: JsonValue,
    projected: &crate::JsonSchema,
) {
    const PATCH_GUIDANCE: &str = "\nThe native parameter schema is a permissive projection. Apply the following JSON Patch (paths are JSON Pointers) to the native parameters schema to reconstruct the authoritative JSON Schema validated before dispatch:\n";
    const FULL_GUIDANCE: &str = "\nThe parameter schema is a permissive projection. The following original JSON Schema is authoritative and is validated before dispatch:\n";
    let original = crate::json_schema::canonical_schema(original);
    if let Ok(projected) = serde_json::to_value(projected) {
        let mut edits = Vec::new();
        collect_mcp_schema_edits(&projected, &original, "", &mut edits);
        if !edits.is_empty()
            && let Ok(patch) = serde_json::to_string(&edits)
            && serialized_schema_exceeds(
                &original,
                (PATCH_GUIDANCE.len() + patch.len()).saturating_sub(FULL_GUIDANCE.len()),
            )
        {
            description.push_str(PATCH_GUIDANCE);
            description.push_str(&patch);
            return;
        }
    }
    description.push_str(FULL_GUIDANCE);
    description.push_str(&original.to_string());
}

// Compare with the compact representation without allocating the original's
// full text or walking its remaining bytes after the decision is known.
fn serialized_schema_exceeds(value: &JsonValue, limit: usize) -> bool {
    struct Counter {
        remaining: usize,
        exceeded: bool,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let Some(remaining) = self.remaining.checked_sub(bytes.len()) else {
                self.exceeded = true;
                return Err(std::io::ErrorKind::WriteZero.into());
            };
            self.remaining = remaining;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { remaining: limit, exceeded: false };
    let _ = serde_json::to_writer(&mut counter, value);
    counter.exceeded
}

#[derive(serde::Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum McpSchemaEdit<'a> {
    Add { path: String, value: &'a JsonValue },
    Remove { path: String },
    Replace { path: String, value: &'a JsonValue },
}

fn collect_mcp_schema_edits<'a>(
    projected: &JsonValue,
    original: &'a JsonValue,
    path: &str,
    edits: &mut Vec<McpSchemaEdit<'a>>,
) {
    match (projected, original) {
        (JsonValue::Object(projected), JsonValue::Object(original)) => {
            let child_path = |key: &str| {
                let key = key.replace('~', "~0").replace('/', "~1");
                format!("{path}/{key}")
            };
            for (key, value) in original {
                let path = child_path(key);
                if let Some(projected) = projected.get(key) {
                    collect_mcp_schema_edits(projected, value, &path, edits);
                } else {
                    edits.push(McpSchemaEdit::Add { path, value });
                }
            }
            for key in projected.keys().filter(|key| !original.contains_key(*key)) {
                edits.push(McpSchemaEdit::Remove {
                    path: child_path(key),
                });
            }
        }
        (JsonValue::Array(projected), JsonValue::Array(original))
            if projected.len() == original.len() =>
        {
            for (index, (projected, original)) in projected.iter().zip(original).enumerate() {
                collect_mcp_schema_edits(projected, original, &format!("{path}/{index}"), edits);
            }
        }
        _ if projected != original => edits.push(McpSchemaEdit::Replace {
            path: path.to_string(),
            value: original,
        }),
        _ => {}
    }
}
