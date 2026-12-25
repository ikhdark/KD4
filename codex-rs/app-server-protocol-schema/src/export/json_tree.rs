//! Owns which JSON schema documents an export contains.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use codex_app_server_protocol_types as types;
use serde_json::Value;
use types::experimental_fields;
use types::schema_support::RawSchemaEntry;
use types::schema_support::export_client_notification_schemas;
use types::schema_support::export_selected_client_param_schemas;
use types::schema_support::export_selected_client_response_schemas;
use types::schema_support::export_server_notification_schemas;
use types::schema_support::export_server_param_schemas;
use types::schema_support::export_server_response_schemas;
use types::schema_support::generate_raw_json_schema;

use super::experimental_methods::experimental_method_types;
use super::experimental_methods::experimental_methods;
use super::json_schema::GeneratedSchema;
use super::json_schema::JSON_V1_ALLOWLIST;
use super::json_schema::constrain_fixed_width_integers;
use super::json_schema::filter_experimental_schema_with_metadata;
use super::json_schema::json_schema_relative_path;
use super::json_schema::normalize_json_schema;
use super::json_schema::normalize_raw_schemas;
use super::json_schema::pretty_json_value_bytes;
use super::json_schema::prune_unreachable_local_definitions;
use super::schema_bundle::build_flat_v2_schema;
use super::schema_bundle::build_schema_bundle;
use super::schema_bundle::ensure_referenced_definitions_present;

type JsonSchemaEmitter = fn() -> Result<RawSchemaEntry>;

/// Generate exactly the JSON fixture bytes without materializing a scratch tree.
#[doc(hidden)]
pub fn generate_json_schema_tree(experimental_api: bool) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    generate_json_schema_values(experimental_api)?
        .into_iter()
        .map(|(path, value)| Ok((path, pretty_json_value_bytes(value)?)))
        .collect()
}

pub(crate) fn generate_json_schema_values(experimental_api: bool) -> Result<BTreeMap<PathBuf, Value>> {
    let envelope_emitters: Vec<JsonSchemaEmitter> = vec![
        || generate_raw_json_schema::<types::RequestId>("RequestId"),
        || generate_raw_json_schema::<types::JSONRPCMessage>("JSONRPCMessage"),
        || generate_raw_json_schema::<types::JSONRPCRequest>("JSONRPCRequest"),
        || generate_raw_json_schema::<types::JSONRPCNotification>("JSONRPCNotification"),
        || generate_raw_json_schema::<types::JSONRPCResponse>("JSONRPCResponse"),
        || generate_raw_json_schema::<types::JSONRPCError>("JSONRPCError"),
        || generate_raw_json_schema::<types::JSONRPCErrorError>("JSONRPCErrorError"),
        || generate_raw_json_schema::<types::OverloadErrorData>("OverloadErrorData"),
        || generate_raw_json_schema::<types::PluginRemoteErrorData>("v2::PluginRemoteErrorData"),
        || generate_raw_json_schema::<types::ThreadErrorData>("v2::ThreadErrorData"),
        || generate_raw_json_schema::<types::ClientRequest>("ClientRequest"),
        || generate_raw_json_schema::<types::ServerRequest>("ServerRequest"),
        || generate_raw_json_schema::<types::ClientNotification>("ClientNotification"),
        || generate_raw_json_schema::<types::ServerNotification>("ServerNotification"),
        || generate_raw_json_schema::<types::StdioConnectionRetiredNotification>("StdioConnectionRetiredNotification"),
    ];

    let mut schemas: Vec<GeneratedSchema> = Vec::new();
    for emit in &envelope_emitters {
        let entry = emit()?;
        schemas.push(normalize_json_schema(entry.name, entry.schema)?);
    }

    // Legacy v1 standalone roots were discarded before bundle assembly. Skip
    // them before building their graphs, but keep v1 dependencies of the
    // allowlisted envelopes. Each selection pass emits a standalone root
    // once per exact Rust type name, in first-registration order.
    let selected = || {
        let mut emitted = HashSet::new();
        move |name: &'static str| {
            name.strip_prefix("v1::")
                .is_none_or(|root| JSON_V1_ALLOWLIST.contains(&root))
                && emitted.insert(name)
        }
    };
    schemas.extend(normalize_raw_schemas(export_selected_client_param_schemas(selected())?)?);
    schemas.extend(normalize_raw_schemas(export_selected_client_response_schemas(selected())?)?);
    schemas.extend(normalize_raw_schemas(export_server_param_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_server_response_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_client_notification_schemas()?)?);
    schemas.extend(normalize_raw_schemas(export_server_notification_schemas()?)?);
    schemas
        .retain(|schema| !schema.in_v1_dir || JSON_V1_ALLOWLIST.contains(&schema.logical_name()));
    for schema in &mut schemas {
        constrain_fixed_width_integers(&mut schema.value);
    }

    let mut tree = schemas
        .iter()
        .filter_map(|schema| {
            json_schema_relative_path(schema).map(|path| (path, schema.value.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let mut bundle = build_schema_bundle(schemas)?;
    let registered_fields = experimental_fields();
    let method_types = experimental_method_types();
    let methods = experimental_methods();
    if !experimental_api {
        filter_experimental_schema_with_metadata(
            &mut bundle,
            &registered_fields,
            &methods,
            &method_types,
        );
        for value in tree.values_mut() {
            filter_experimental_schema_with_metadata(
                value,
                &registered_fields,
                &methods,
                &method_types,
            );
        }
        for schema in tree.values_mut() {
            prune_unreachable_local_definitions(schema);
        }
        for type_name in &method_types {
            for directory in ["", "v1", "v2"] {
                tree.remove(&Path::new(directory).join(format!("{type_name}.json")));
            }
        }
    }
    // Responses are independent roots, not reachable from the request
    // union. Use all retained documents and their transitive dependencies.
    // Both the mixed and flat bundle must publish the same filtered graph.
    if !experimental_api {
        let mut exported = HashSet::new();
        for (path, schema) in &tree {
            if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                exported.insert(name);
            }
            for key in ["definitions", "$defs"] {
                if let Some(defs) = schema.get(key).and_then(Value::as_object) {
                    exported.extend(defs.keys().map(String::as_str));
                }
            }
        }
        if let Some(defs) = bundle.get_mut("definitions").and_then(Value::as_object_mut) {
            defs.retain(|name, _| name == "v2" || exported.contains(name.as_str()));
            if let Some(v2) = defs.get_mut("v2").and_then(Value::as_object_mut) {
                v2.retain(|name, _| exported.contains(name.as_str()));
            }
        }
    }
    ensure_referenced_definitions_present(&bundle, "mixed", false)?;
    let flat_v2_bundle = build_flat_v2_schema(&bundle)?;
    tree.insert(
        PathBuf::from("codex_app_server_protocol.schemas.json"),
        bundle,
    );
    tree.insert(
        PathBuf::from("codex_app_server_protocol.v2.schemas.json"),
        flat_v2_bundle,
    );
    Ok(tree)
}
