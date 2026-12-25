//! Owns the result envelope around an MCP output schema.

use serde_json::Value as JsonValue;
use serde_json::json;

use crate::json_schema::SchemaResourceDialect;
use crate::json_schema::local_schema_pointer;

pub fn mcp_call_tool_result_output_schema(mut structured_content_schema: JsonValue) -> JsonValue {
    // The payload was authored as a standalone resource. Give an anonymous
    // payload a distinct document identity before embedding it so fragment and
    // recursive references still resolve against the payload, not the envelope.
    if let Some(payload) = structured_content_schema.as_object_mut() {
        let dialect = SchemaResourceDialect::Current.for_schema(payload);
        let id_key = dialect.id_key();
        let ignores_id = dialect.ignores_id(payload);
        let payload_id = payload.get(id_key);
        // Legacy fragment-only IDs name anchors, not independent resources.
        // Preserve their declared anchor while separating payload root pointers
        // from the envelope.
        let has_legacy_root_anchor = !matches!(dialect, SchemaResourceDialect::Current)
            && payload_id
                .and_then(JsonValue::as_str)
                .is_some_and(|id| id.starts_with('#') && id.len() > 1);
        if (ignores_id
            || has_legacy_root_anchor
            || payload_id.is_none_or(|id| matches!(id.as_str(), Some("" | "#"))))
            && has_payload_local_reference(payload, dialect)
        {
            // A query-only identifier keeps the inherited base path, unlike
            // a path or an absolute synthetic URI, so ordinary relative URI
            // references keep their resolution base.
            let id = json!("?x-codex-mcp-result=structured-content");
            if ignores_id || has_legacy_root_anchor {
                // Draft 04/06/07 ignore siblings of a schema's root $ref.
                // Put the resource ID on an outer schema without replacing a
                // legacy anchor, and keep local pointers rooted in the payload.
                let mut original = std::mem::take(payload);
                if let Some(dialect) = original.remove("$schema") {
                    payload.insert("$schema".into(), dialect);
                }
                rebase_legacy_payload_pointers(&mut original, dialect);
                payload.insert("allOf".into(), json!([JsonValue::Object(original)]));
            }
            payload.insert(id_key.into(), id);
        }
    }
    let envelope_dialect = structured_content_schema.get("$schema").cloned();
    let mut schema = json!({
        (codex_code_mode_protocol::MCP_RESULT_SCHEMA_MARKER): true,
        "type": "object",
        "properties": {
            "content": {
                "type": "array",
                "items": {
                    "type": "object"
                }
            },
            "structuredContent": null,
            "isError": {
                "type": "boolean"
            },
            "_meta": {
                "type": "object"
            }
        },
        "required": ["content"],
        "additionalProperties": false
    });
    // The marker also lets Code Mode render the schema from the payload root.
    // Select the envelope's resource rules as well as those of the payload.
    if let Some(dialect @ JsonValue::String(_)) = envelope_dialect {
        schema["$schema"] = dialect;
    }
    schema["properties"]["structuredContent"] = structured_content_schema;
    schema
}

const MCP_SCHEMA_TABLE_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

const MCP_SCHEMA_CHILD_KEYS: &[&str] = &[
    "items",
    "prefixItems",
    "additionalItems",
    "additionalProperties",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contains",
    "propertyNames",
    "contentSchema",
    "not",
    "if",
    "then",
    "else",
    "allOf",
    "anyOf",
    "oneOf",
];

fn rebase_legacy_payload_pointers(
    schema: &mut serde_json::Map<String, JsonValue>,
    dialect: SchemaResourceDialect,
) {
    for key in ["$ref", "$recursiveRef", "$dynamicRef"] {
        if let Some(reference) = schema.get_mut(key)
            && let Some(reference_text) = reference.as_str()
            && local_schema_pointer(reference_text).is_some()
        {
            let fragment = reference_text.strip_prefix('#').unwrap_or(reference_text);
            *reference = json!(format!("#/allOf/0{fragment}"));
        }
    }
    for &key in MCP_SCHEMA_TABLE_KEYS {
        if let Some(children) = schema.get_mut(key).and_then(JsonValue::as_object_mut) {
            for child in children.values_mut() {
                rebase_legacy_child_pointers(child, dialect);
            }
        }
    }
    for &key in MCP_SCHEMA_CHILD_KEYS {
        if let Some(child) = schema.get_mut(key) {
            if let Some(children) = child.as_array_mut() {
                for child in children {
                    rebase_legacy_child_pointers(child, dialect);
                }
            } else {
                rebase_legacy_child_pointers(child, dialect);
            }
        }
    }
}

fn rebase_legacy_child_pointers(schema: &mut JsonValue, inherited: SchemaResourceDialect) {
    let Some(schema) = schema.as_object_mut() else {
        return;
    };
    let dialect = inherited.for_schema(schema);
    if !has_independent_schema_id(schema, dialect) {
        rebase_legacy_payload_pointers(schema, dialect);
    }
}

fn has_independent_schema_id(
    schema: &serde_json::Map<String, JsonValue>,
    dialect: SchemaResourceDialect,
) -> bool {
    !dialect.ignores_id(schema)
        && schema
            .get(dialect.id_key())
            .and_then(JsonValue::as_str)
            .is_some_and(|id| !id.is_empty() && !id.starts_with('#'))
}

fn has_child_reference(schema: &JsonValue, inherited: SchemaResourceDialect) -> bool {
    let Some(schema) = schema.as_object() else {
        return false;
    };
    let dialect = inherited.for_schema(schema);
    if has_independent_schema_id(schema, dialect) {
        return false;
    }
    has_payload_local_reference(schema, dialect)
}

/// Inspect schema positions only. Literal data (for example defaults and
/// enum values) may also contain objects with keys named `$ref`.
fn has_payload_local_reference(
    schema: &serde_json::Map<String, JsonValue>,
    dialect: SchemaResourceDialect,
) -> bool {
    if ["$ref", "$recursiveRef", "$dynamicRef"]
        .into_iter()
        .filter_map(|key| schema.get(key).and_then(JsonValue::as_str))
        .any(|reference| reference.is_empty() || reference.starts_with('#'))
    {
        return true;
    }
    for &key in MCP_SCHEMA_TABLE_KEYS {
        if schema
            .get(key)
            .and_then(JsonValue::as_object)
            .is_some_and(|children| {
                children
                    .values()
                    .any(|child| has_child_reference(child, dialect))
            })
        {
            return true;
        }
    }
    for &key in MCP_SCHEMA_CHILD_KEYS {
        if schema.get(key).is_some_and(|child| match child {
            JsonValue::Array(children) => children
                .iter()
                .any(|child| has_child_reference(child, dialect)),
            _ => has_child_reference(child, dialect),
        }) {
            return true;
        }
    }
    false
}
