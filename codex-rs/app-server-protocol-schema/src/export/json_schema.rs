//! JSON schema traversal, normalization, and canonical serialization.

mod filtering;
mod titles;
mod wire_constraints;

pub(super) use self::filtering::filter_experimental_schema_with_metadata;
pub(super) use self::filtering::prune_unreachable_local_definitions;
use self::filtering::strip_v1_client_request_variants_from_json_schema;
use self::filtering::strip_v1_server_notification_variants_from_json_schema;
pub(super) use self::titles::annotate_schema;
pub(super) use self::titles::remove_schema_titles;
use self::wire_constraints::constrain_app_server_object;
use super::GeneratedSchema;
use super::JSON_V1_ALLOWLIST;
use super::ensure_dir;
use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types as types;
use schemars::JsonSchema;
use schemars::schema_for;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use std::borrow::Cow;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use types::schema_support::RawSchemaEntry;
use types::schema_support::rpc_envelope_exclusion;

pub(super) const IGNORED_DEFINITIONS: &[&str] = &["Option<()>"];
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties", "patternProperties", "dependentSchemas", "dependencies",
];
const SCHEMA_VALUE_KEYWORDS: &[&str] = &[
    "items", "additionalItems", "additionalProperties", "contains", "propertyNames",
    "not", "if", "then", "else", "unevaluatedProperties", "unevaluatedItems",
    "contentSchema", "schema", "allOf", "anyOf", "oneOf", "prefixItems",
];

/// Visit only schema-valued keywords; annotation values are opaque instances.
pub(super) fn for_each_schema_child(value: &Value, include_definitions: bool, visit: &mut impl FnMut(&Value)) {
    let Some(map) = value.as_object() else { return; };
    for key in SCHEMA_MAP_KEYWORDS {
        if let Some(children) = map.get(*key).and_then(Value::as_object) {
            for child in children.values() { visit(child); }
        }
    }
    for key in SCHEMA_VALUE_KEYWORDS {
        if let Some(child) = map.get(*key) {
            if let Some(children) = child.as_array() {
                for child in children { visit(child); }
            } else { visit(child); }
        }
    }
    if include_definitions {
        for key in ["definitions", "$defs"] {
            if let Some(children) = map.get(key).and_then(Value::as_object) {
                for (name, child) in children {
                    if name == "v2" {
                        if let Some(namespace) = child.as_object() {
                            for child in namespace.values() { visit(child); }
                        }
                    } else { visit(child); }
                }
            }
        }
    }
}

pub(super) fn for_each_schema_child_mut(value: &mut Value, include_definitions: bool, visit: &mut impl FnMut(&mut Value)) {
    let Some(map) = value.as_object_mut() else { return; };
    for key in SCHEMA_MAP_KEYWORDS {
        if let Some(children) = map.get_mut(*key).and_then(Value::as_object_mut) {
            for child in children.values_mut() { visit(child); }
        }
    }
    for key in SCHEMA_VALUE_KEYWORDS {
        if let Some(child) = map.get_mut(*key) {
            if let Some(children) = child.as_array_mut() {
                for child in children { visit(child); }
            } else { visit(child); }
        }
    }
    if include_definitions {
        for key in ["definitions", "$defs"] {
            if let Some(children) = map.get_mut(key).and_then(Value::as_object_mut) {
                for (name, child) in children {
                    if name == "v2" {
                        if let Some(namespace) = child.as_object_mut() {
                            for child in namespace.values_mut() { visit(child); }
                        }
                    } else { visit(child); }
                }
            }
        }
    }
}

/// Decode the owning definition token, retaining any pointer tail for full validation.
pub(super) fn local_definition_name<'a>(
    reference: &'a str,
    definitions_key: &str,
) -> Option<Cow<'a, str>> {
    let suffix = reference
        .strip_prefix("#/")?
        .strip_prefix(definitions_key)?
        .strip_prefix('/')?;
    let token = suffix.split('/').next()?;
    if !token.contains('~') {
        return Some(Cow::Borrowed(token));
    }
    let mut chars = token.chars();
    let mut decoded = String::with_capacity(token.len());
    while let Some(ch) = chars.next() {
        if ch == '~' {
            decoded.push(match chars.next()? {
                '0' => '~',
                '1' => '/',
                _ => return None,
            });
        } else {
            decoded.push(ch);
        }
    }
    Some(Cow::Owned(decoded))
}

pub(super) fn normalize_raw_schemas(schemas: Vec<RawSchemaEntry>) -> Result<Vec<GeneratedSchema>> {
    schemas
        .into_iter()
        .map(|entry| normalize_json_schema(entry.name, entry.schema))
        .collect()
}

fn add_rpc_envelope_exclusion(name: &str, schema: &mut Value) {
    if let Some(exclusion) = rpc_envelope_exclusion(name)
        && let Some(object) = schema.as_object_mut()
    {
        object.insert("not".into(), exclusion);
    }
}

pub(super) fn normalize_json_schema(name: &str, mut schema_value: Value) -> Result<GeneratedSchema> {
    let file_stem = name.trim();
    let (raw_namespace, logical_name) = split_namespace(file_stem);
    // Keep the named roots and the union's copies identical before bundle
    // assembly deduplicates their definitions. Non-reserved extensions stay open.
    if raw_namespace.is_none() {
        add_rpc_envelope_exclusion(logical_name, &mut schema_value);
        if matches!(logical_name, "ClientRequest" | "ServerRequest") {
            // Keep typed requests in sync with the optional transport field,
            // including the exact generic request schema for the trace object.
            let rpc = types::schema_support::generate_raw_json_schema::<types::JSONRPCRequest>(
                "JSONRPCRequest",
            )?.schema;
            schema_value["properties"]["trace"] = rpc["properties"]["trace"].clone();
            schema_value["definitions"]["W3cTraceContext"] =
                rpc["definitions"]["W3cTraceContext"].clone();
        }
        if logical_name == "JSONRPCMessage"
            && let Some(definitions) = schema_value.get_mut("definitions").and_then(Value::as_object_mut)
        {
            for (name, definition) in definitions {
                add_rpc_envelope_exclusion(name, definition);
            }
        }
    }
    let include_in_json_codegen =
        raw_namespace != Some("v1") || JSON_V1_ALLOWLIST.contains(&logical_name);
    if include_in_json_codegen {
        if file_stem == "ClientRequest" {
            strip_v1_client_request_variants_from_json_schema(&mut schema_value);
        } else if file_stem == "ServerNotification" {
            strip_v1_server_notification_variants_from_json_schema(&mut schema_value);
        }
        if logical_name == "CodexErrorInfo" {
            open_wire_error_info(&mut schema_value);
        }
        for key in ["definitions", "$defs"] {
            if let Some(Value::Object(definitions)) = schema_value.get_mut(key)
                && let Some(error_schema) = definitions.get_mut("CodexErrorInfo")
            {
                open_wire_error_info(error_schema);
            }
        }
        // Apply the same assertions to standalone roots and envelope definitions.
        if logical_name != "RolloutLine" {
            constrain_app_server_object(logical_name, &mut schema_value);
            if let Some(definitions) = schema_value
                .get_mut("definitions")
                .and_then(Value::as_object_mut)
            {
                for (name, definition) in definitions {
                    constrain_app_server_object(name, definition);
                }
            }
        }
        // Definition keys returned by Schemars are already disambiguated.
        // Their suffixes do not identify collisions; bundle insertion checks
        // distinct schemas competing for the same published definition slot.
        annotate_schema(&mut schema_value, Some(file_stem));
    }
    let namespace = match raw_namespace {
        Some("v1") | None => None,
        Some(ns) => Some(ns.to_string()),
    };
    Ok(GeneratedSchema {
        in_v1_dir: raw_namespace == Some("v1"),
        namespace,
        logical_name: logical_name.to_string(),
        value: schema_value,
    })
}

fn open_wire_error_info(schema: &mut Value) {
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

pub(super) fn json_schema_relative_path(schema: &GeneratedSchema) -> Option<PathBuf> {
    if IGNORED_DEFINITIONS.contains(&schema.logical_name.as_str())
        || (schema.in_v1_dir && !JSON_V1_ALLOWLIST.contains(&schema.logical_name.as_str()))
    {
        return None;
    }
    let namespace = if schema.in_v1_dir {
        "v1"
    } else {
        schema.namespace.as_deref().unwrap_or("")
    };
    Some(Path::new(namespace).join(format!("{}.json", schema.logical_name)))
}

fn generate_json_schema<T>(name: &str) -> Result<GeneratedSchema>
where
    T: JsonSchema,
{
    let schema = schema_for!(T);
    normalize_json_schema(name, serde_json::to_value(schema)?)
}

pub(super) fn write_json_schema<T: JsonSchema>(out_dir: &Path, name: &str) -> Result<()> {
    let mut schema = generate_json_schema::<T>(name)?;
    constrain_fixed_width_integers(&mut schema.value);
    if let Some(relative_path) = json_schema_relative_path(&schema) {
        let path = out_dir.join(relative_path);
        if let Some(parent) = path.parent() {
            ensure_dir(parent)?;
        }
        write_pretty_json(path, &schema.value)?;
    }
    Ok(())
}

/// Schemars' machine-width formats are annotations, not Draft-07 range checks.
pub(super) fn constrain_fixed_width_integers(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut()
        && object.get("type").is_some_and(|kind| {
            kind.as_str() == Some("integer")
                || kind.as_array().is_some_and(|kinds| {
                    kinds.iter().any(|kind| kind.as_str() == Some("integer"))
                })
        })
    {
        let bounds = match object.get("format").and_then(Value::as_str) {
            Some("int8") => Some((i64::from(i8::MIN), i8::MAX as u64)),
            Some("int16") => Some((i64::from(i16::MIN), i16::MAX as u64)),
            Some("int32") => Some((i64::from(i32::MIN), i32::MAX as u64)),
            Some("int64") => Some((i64::MIN, i64::MAX as u64)),
            Some("uint8") => Some((0, u64::from(u8::MAX))),
            Some("uint16") => Some((0, u64::from(u16::MAX))),
            Some("uint32") => Some((0, u64::from(u32::MAX))),
            Some("uint64") => Some((0, u64::MAX)),
            Some("uint") => Some((0, usize::MAX as u64)),
            _ => None,
        };
        if let Some((min, max)) = bounds {
            enforce_integer_bound(object, "minimum", Value::from(min), std::cmp::Ordering::is_gt);
            enforce_integer_bound(object, "maximum", Value::from(max), std::cmp::Ordering::is_lt);
        }
    }
    for_each_schema_child_mut(schema, true, &mut constrain_fixed_width_integers);
}

fn enforce_integer_bound(
    object: &mut Map<String, Value>,
    keyword: &str,
    bound: Value,
    is_stricter: impl FnOnce(std::cmp::Ordering) -> bool,
) {
    fn exact_integer(value: &Value) -> Option<i128> {
        value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
    }

    let order = object.get(keyword).and_then(|existing| {
        match (exact_integer(existing), exact_integer(&bound)) {
            (Some(existing), Some(bound)) => Some(existing.cmp(&bound)),
            // Schemars' explicit range attributes may use floating-point values.
            _ => existing.as_f64()?.partial_cmp(&bound.as_f64()?),
        }
    });
    if !order.is_some_and(is_stricter) {
        // Keep the integer representation exact, particularly at the 64-bit limits.
        object.insert(keyword.into(), bound);
    }
}

fn write_pretty_json(path: PathBuf, value: &impl Serialize) -> Result<()> {
    let json = pretty_json_bytes(value)
        .with_context(|| format!("Failed to serialize JSON schema to {}", path.display()))?;
    fs::write(&path, json).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn pretty_json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    pretty_json_value_bytes(serde_json::to_value(value)?)
}

pub(super) fn pretty_json_value_bytes(mut value: Value) -> Result<Vec<u8>> {
    // Workspace feature unification can enable serde_json/preserve_order.
    // Fixtures must retain the same canonical ordering in either build.
    value.sort_all_objects();
    Ok(serde_json::to_vec_pretty(&value)?)
}

/// Split a fully-qualified type name like "v2::Type" into its namespace and logical name.
fn split_namespace(name: &str) -> (Option<&str>, &str) {
    name.split_once("::")
        .map_or((None, name), |(ns, rest)| (Some(ns), rest))
}

fn string_literal(value: &Value) -> Option<&str> {
    value.get("const").and_then(Value::as_str).or_else(|| {
        value
            .get("enum")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
    })
}
