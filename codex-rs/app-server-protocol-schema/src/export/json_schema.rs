//! JSON schema traversal, normalization, and canonical serialization.

mod filtering;
mod integer_bounds;
mod titles;
mod traversal;
mod wire_constraints;

pub(super) use self::filtering::filter_experimental_schema_with_metadata;
pub(super) use self::filtering::prune_unreachable_local_definitions;
use self::filtering::strip_v1_client_request_variants_from_json_schema;
use self::filtering::strip_v1_server_notification_variants_from_json_schema;
pub(super) use self::titles::annotate_schema;
pub(super) use self::titles::remove_schema_titles;
use self::wire_constraints::constrain_app_server_object;
use super::ensure_dir;
use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types as types;
use schemars::JsonSchema;
use schemars::schema_for;
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use types::schema_support::RawSchemaEntry;
use types::schema_support::rpc_envelope_exclusion;
pub(super) use integer_bounds::constrain_fixed_width_integers;
pub(super) use traversal::for_each_schema_child;
pub(super) use traversal::for_each_schema_child_mut;
pub(super) use traversal::local_definition_name;
use crate::export::json_schema::wire_constraints::error_info::open_wire_error_info;
use traversal::SCHEMA_MAP_KEYWORDS;
use traversal::SCHEMA_VALUE_KEYWORDS;

pub(super) const IGNORED_DEFINITIONS: &[&str] = &["Option<()>"];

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

pub(super) const JSON_V1_ALLOWLIST: &[&str] = &["InitializeParams", "InitializeResponse"];

#[derive(Clone)]
pub(crate) struct GeneratedSchema {
    pub(super) namespace: Option<String>,
    pub(super) logical_name: String,
    pub(super) value: Value,
    pub(super) in_v1_dir: bool,
}

impl GeneratedSchema {
    pub(super) fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub(super) fn logical_name(&self) -> &str {
        &self.logical_name
    }

    pub(super) fn value(&self) -> &Value {
        &self.value
    }
}
