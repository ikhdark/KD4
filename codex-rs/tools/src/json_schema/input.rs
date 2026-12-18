use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeSet;

use super::CARDINALITY_KEYS;
use super::COMPOSITION_SCHEMA_KEYS;
use super::DEFINITION_TABLE_KEYS;
use super::DefinitionTraversal;
use super::JsonSchema;
use super::JsonSchemaPrimitiveType;
use super::JsonSchemaType;
use super::SchemaResourceDialect;
use super::UNSUPPORTED_ASSERTION_KEYS;
use super::exact_u64_cardinality;
use super::for_each_schema_child;
use super::references::prune_unreachable_definitions;
use super::references::validate_local_schema_pointers;
use super::schema_type_from_str;

/// Parse the tool `input_schema` or return an error for invalid schema.
pub fn parse_tool_input_schema(input_schema: &JsonValue) -> Result<JsonSchema, serde_json::Error> {
    parse_owned_tool_input_schema(input_schema.clone())
}

pub(crate) fn parse_owned_tool_input_schema(
    input_schema: JsonValue,
) -> Result<JsonSchema, serde_json::Error> {
    // Descriptions carry restrictions validation cannot express. Bound their
    // presentation at discovery/output boundaries, never the stored contract.
    prepare_tool_input_schema(input_schema)
}

/// Compatibility entry point; all parsing preserves authoritative guidance.
pub fn parse_tool_input_schema_without_compaction(
    input_schema: &JsonValue,
) -> Result<JsonSchema, serde_json::Error> {
    parse_tool_input_schema(input_schema)
}

fn prepare_tool_input_schema(mut input_schema: JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let mut features = SchemaFeatures::default();
    validate_schema_nodes(&input_schema, "#", &mut features)?;
    // Compatibility is limited to the callable argument envelope. Nested
    // applicators constrain their own instance types, not all JSON values.
    if let Some(map) = input_schema.as_object_mut()
        && !map.contains_key("type")
        && !map.contains_key("$ref")
        && !map.contains_key("enum")
        && !map.contains_key("const")
        && !has_composition_keyword(map)
        && ["properties", "required", "additionalProperties"]
            .iter()
            .any(|key| map.contains_key(*key))
    {
        map.insert("type".into(), json!("object"));
    }
    if features.definitions {
        prune_unreachable_definitions(&mut input_schema);
    }
    if features.references {
        // Validate authored locations before compatibility can add defaults.
        validate_local_schema_pointers(&input_schema, &input_schema, "", SchemaResourceDialect::Current)?;
    }
    sanitize_json_schema(&mut input_schema, SchemaResourceDialect::Current);
    reject_unsupported_assertions(&input_schema)?;
    let schema = deserialize_tool_input_schema(input_schema)?;
    if features.references {
        // Lowering and typed conversion can both remove target locations.
        let retained = serde_json::to_value(&schema)?;
        validate_local_schema_pointers(&retained, &retained, "", SchemaResourceDialect::Current)?;
    }
    Ok(schema)
}

#[derive(Default)]
struct SchemaFeatures {
    definitions: bool,
    references: bool,
}

fn validate_schema_nodes(value: &JsonValue, path: &str, features: &mut SchemaFeatures) -> Result<(), serde_json::Error> {
    if let JsonValue::Array(values) = value {
        for (index, value) in values.iter().enumerate() {
            validate_schema_nodes(value, &format!("{path}/{index}"), features)?;
        }
    } else if let JsonValue::Object(map) = value {
        features.references |= map.contains_key("$ref");
        features.definitions |= DEFINITION_TABLE_KEYS.iter().any(|key| map.contains_key(*key));
        validate_schema_assertions(map, path)?;
        if let Some(value) = map.get("type") {
            let valid = match value {
                JsonValue::String(name) => schema_type_from_str(name).is_some(),
                JsonValue::Array(names) => {
                    let mut seen = BTreeSet::new();
                    !names.is_empty() && names.iter().all(|name| {
                        name.as_str().is_some_and(|name| {
                            schema_type_from_str(name).is_some() && seen.insert(name)
                        })
                    })
                }
                _ => false,
            };
            if !valid {
                return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                    "invalid JSON Schema type at {path}/type: {value}"
                )));
            }
        }
        for key in ["properties", "$defs", "definitions"] {
            if let Some(entries) = map.get(key).and_then(JsonValue::as_object) {
                for (name, child) in entries {
                    let name = name.replace('~', "~0").replace('/', "~1");
                    validate_schema_nodes(child, &format!("{path}/{key}/{name}"), features)?;
                }
            }
        }
        for key in ["items", "additionalProperties", "anyOf", "oneOf", "allOf"] {
            if let Some(child) = map.get(key) {
                validate_schema_nodes(child, &format!("{path}/{key}"), features)?;
            }
        }
    }
    Ok(())
}

fn validate_schema_assertions(
    map: &serde_json::Map<String, JsonValue>,
    path: &str,
) -> Result<(), serde_json::Error> {
    let invalid = |key: &str, reason: &str| {
        <serde_json::Error as serde::de::Error>::custom(format!(
            "invalid JSON Schema assertion at {path}/{key}: {reason}"
        ))
    };
    for key in CARDINALITY_KEYS.iter().copied().chain([
        "$ref", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum",
        "properties", "items", "additionalProperties",
    ]) {
        if map.get(key).is_some_and(JsonValue::is_null) {
            return Err(invalid(key, "null is not an assertion value"));
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "enum"] {
        if map.get(key).is_some_and(|value| value.as_array().is_none_or(Vec::is_empty)) {
            return Err(invalid(key, "expected a nonempty array"));
        }
    }
    if map.get("multipleOf").is_some_and(|value| !value.as_f64().is_some_and(|n| n > 0.0)) {
        return Err(invalid("multipleOf", "expected a positive number"));
    }
    if let Some(value) = map.get("required") {
        let mut names = BTreeSet::new();
        if !value.as_array().is_some_and(|values| {
            values.iter().all(|value| value.as_str().is_some_and(|name| names.insert(name)))
        }) {
            return Err(invalid("required", "expected an array of unique strings"));
        }
    }
    if let Some(value) = map.get("pattern") {
        let pattern = value.as_str().ok_or_else(|| invalid("pattern", "expected a string"))?;
        // Compile with the runtime engine, without loading other schema resources.
        jsonschema::validator_for(&json!({ "pattern": pattern }))
            .map_err(|_| invalid("pattern", "invalid regular expression"))?;
    }
    Ok(())
}

fn reject_unsupported_assertions(value: &JsonValue) -> Result<(), serde_json::Error> {
    match value {
        JsonValue::Array(values) => {
            for value in values {
                reject_unsupported_assertions(value)?;
            }
        }
        JsonValue::Object(map) => {
            for key in UNSUPPORTED_ASSERTION_KEYS {
                if map.contains_key(*key) {
                    return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                        "unsupported tool input schema assertion: {key}"
                    )));
                }
            }
            let mut result = Ok(());
            for_each_schema_child(map, DefinitionTraversal::Include, &mut |child| {
                if result.is_ok() {
                    result = reject_unsupported_assertions(child);
                }
            });
            result?;
        }
        _ => {}
    }
    Ok(())
}

fn deserialize_tool_input_schema(input_schema: JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let schema: JsonSchema = serde_json::from_value(input_schema)?;
    if matches!(
        schema.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Null))
    ) {
        return Err(singleton_null_schema_error());
    }
    Ok(schema)
}

fn has_composition_keyword(map: &serde_json::Map<String, JsonValue>) -> bool {
    COMPOSITION_SCHEMA_KEYS
        .into_iter()
        .any(|key| map.contains_key(key))
}

/// Sanitize a JSON Schema (as serde_json::Value) so it can fit our limited
/// schema representation. This function:
/// - Ensures every typed schema object has a `"type"` when required.
/// - Preserves explicit `anyOf`, `oneOf`, and `allOf`.
/// - Preserves `$ref` and reachable local `$defs` / `definitions`.
/// - Collapses `const` into single-value `enum`.
/// - Fills required child fields for object/array schema types, including
///   nullable unions, with permissive defaults when absent.
/// - Preserves supported annotations on untyped schemas.
fn sanitize_json_schema(value: &mut JsonValue, inherited: SchemaResourceDialect) {
    match value {
        JsonValue::Bool(true) => {
            *value = json!({});
        }
        // A false schema cannot be represented; leave it for deserialization to reject.
        JsonValue::Bool(false) => {}
        JsonValue::Array(values) => {
            for value in values {
                sanitize_json_schema(value, inherited);
            }
        }
        JsonValue::Object(map) => {
            let dialect = inherited.for_schema(map);
            for key in CARDINALITY_KEYS {
                if let Some(number) = map.get(key).and_then(JsonValue::as_number)
                    && number.as_u64().is_none()
                    && let Some(number) = exact_u64_cardinality(number)
                {
                    map.insert(key.to_string(), JsonValue::Number(number.into()));
                }
            }
            if let Some(properties) = map.get_mut("properties")
                && let Some(properties_map) = properties.as_object_mut()
            {
                for value in properties_map.values_mut() {
                    sanitize_json_schema(value, dialect);
                }
            }
            if let Some(items) = map.get_mut("items") {
                sanitize_json_schema(items, dialect);
            }
            if let Some(additional_properties) = map.get_mut("additionalProperties")
                && !matches!(additional_properties, JsonValue::Bool(_))
            {
                sanitize_json_schema(additional_properties, dialect);
            }
            if let Some(value) = map.get_mut("prefixItems") {
                sanitize_json_schema(value, dialect);
            }
            for key in COMPOSITION_SCHEMA_KEYS {
                if let Some(value) = map.get_mut(key) {
                    sanitize_json_schema(value, dialect);
                }
            }
            for table in DEFINITION_TABLE_KEYS {
                sanitize_schema_table(map, table, dialect);
            }

            if let Some(const_value) = map.remove("const")
                && !matches!(dialect, SchemaResourceDialect::Draft04)
            {
                if map.contains_key("enum") {
                    let constraint = json!({"enum": [const_value]});
                    match map.entry("allOf").or_insert_with(|| json!([])) {
                        JsonValue::Array(variants) => variants.push(constraint),
                        // Optional schema fields treat null as absent during deserialization.
                        value @ JsonValue::Null => *value = json!([constraint]),
                        // Leave malformed composition for deserialization to reject.
                        _ => {}
                    }
                } else {
                    map.insert("enum".to_string(), JsonValue::Array(vec![const_value]));
                }
            }

            let schema_types = normalized_schema_types(map);
            if schema_types.is_empty() {
                map.remove("type");
                return;
            }

            write_schema_types(map, &schema_types);
            ensure_default_children_for_schema_types(map, &schema_types);
        }
        _ => {}
    }
}

/// Sanitize a schema definition table before deserializing into `JsonSchema`.
///
/// Definition tables must be objects. Codex keeps valid definition tables and
/// recursively applies the same compatibility lowering used for inline schemas,
/// but drops malformed tables so `strict: false` tool registration degrades
/// gracefully instead of failing on an unreachable or invalid definition table.
fn sanitize_schema_table(
    map: &mut serde_json::Map<String, JsonValue>,
    key: &str,
    dialect: SchemaResourceDialect,
) {
    let should_remove = match map.get_mut(key) {
        Some(JsonValue::Object(definitions)) => {
            for definition in definitions.values_mut() {
                sanitize_json_schema(definition, dialect);
            }
            false
        }
        Some(_) => true,
        None => false,
    };

    if should_remove {
        map.remove(key);
    }
}

fn ensure_default_children_for_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    if schema_types.contains(&JsonSchemaPrimitiveType::Object) && !map.contains_key("properties") {
        map.insert(
            "properties".to_string(),
            JsonValue::Object(serde_json::Map::new()),
        );
    }

    if schema_types.contains(&JsonSchemaPrimitiveType::Array) && !map.contains_key("items") {
        map.insert("items".to_string(), json!({}));
    }
}

fn normalized_schema_types(
    map: &serde_json::Map<String, JsonValue>,
) -> Vec<JsonSchemaPrimitiveType> {
    let Some(schema_type) = map.get("type") else {
        return Vec::new();
    };

    match schema_type {
        JsonValue::String(schema_type) => schema_type_from_str(schema_type).into_iter().collect(),
        JsonValue::Array(schema_types) => schema_types
            .iter()
            .filter_map(JsonValue::as_str)
            .filter_map(schema_type_from_str)
            .collect(),
        _ => Vec::new(),
    }
}

fn write_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    match schema_types {
        [] => {
            map.remove("type");
        }
        [schema_type] => {
            map.insert(
                "type".to_string(),
                JsonValue::String(schema_type_name(*schema_type).to_string()),
            );
        }
        _ => {
            map.insert(
                "type".to_string(),
                JsonValue::Array(
                    schema_types
                        .iter()
                        .map(|schema_type| {
                            JsonValue::String(schema_type_name(*schema_type).to_string())
                        })
                        .collect(),
                ),
            );
        }
    }
}

fn schema_type_name(schema_type: JsonSchemaPrimitiveType) -> &'static str {
    match schema_type {
        JsonSchemaPrimitiveType::String => "string",
        JsonSchemaPrimitiveType::Number => "number",
        JsonSchemaPrimitiveType::Boolean => "boolean",
        JsonSchemaPrimitiveType::Integer => "integer",
        JsonSchemaPrimitiveType::Object => "object",
        JsonSchemaPrimitiveType::Array => "array",
        JsonSchemaPrimitiveType::Null => "null",
    }
}

fn singleton_null_schema_error() -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "tool input schema must not be a singleton null type",
    ))
}
