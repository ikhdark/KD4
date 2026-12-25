//! Owns the open form of the exported error classification.

use serde_json::Value;

pub(in crate::export::json_schema) fn open_wire_error_info(schema: &mut Value) {
    // Internal RolloutLine schemas use core's strict snake_case enum.
    // Only the app-server wire enum is open.
    if let Value::Object(error_schema) = schema
        && error_schema.get("oneOf").and_then(Value::as_array).is_some_and(|variants| {
            variants.iter().any(|variant| {
                variant.get("enum").and_then(Value::as_array).is_some_and(|tags| {
                    tags.iter().any(|tag| tag.as_str() == Some("contextWindowExceeded"))
                })
            })
        })
        && let Some(Value::Array(mut variants)) = error_schema.remove("oneOf")
    {
        let known_tags: Vec<Value> = variants.iter().flat_map(|variant| {
            variant.get("enum").and_then(Value::as_array).cloned()
                .unwrap_or_else(|| variant.get("properties").and_then(Value::as_object)
                    .map(|properties| properties.keys().cloned().map(Value::String).collect())
                    .unwrap_or_default())
        }).collect();
        variants.push(serde_json::json!({
            "type": "string", "not": { "enum": known_tags }
        }));
        variants.push(serde_json::json!({
            "type": "object", "minProperties": 1, "maxProperties": 1,
            "propertyNames": { "not": { "enum": known_tags } }
        }));
        error_schema.insert("anyOf".to_string(), Value::Array(variants));
    }
}
