//! Filter experimental and legacy API variants and prune unreachable local definitions.

use super::for_each_schema_child;
use super::for_each_schema_child_mut;
use super::local_definition_name;
use super::string_literal;
use crate::export::EXPERIMENTAL_LOGIN_ACCOUNT_TAGS;
use crate::export::LOGIN_ACCOUNT_PARAMS;
use crate::export::LOGIN_ACCOUNT_TAG;
use codex_app_server_protocol_types as types;
use serde_json::Map;
use serde_json::Value;
use std::collections::HashSet;
use types::schema_support::SERVER_NOTIFICATION_METADATA;

const V1_CLIENT_REQUEST_METHODS: &[&str] =
    &["getConversationSummary", "gitDiffToRemote", "getAuthStatus"];

pub(in crate::export) fn filter_experimental_schema_with_metadata(
    bundle: &mut Value,
    registered_fields: &[&'static types::ExperimentalField],
    methods: &HashSet<&str>,
    method_types: &HashSet<String>,
) {
    filter_experimental_fields_in_root(bundle, registered_fields);
    filter_experimental_fields_in_definitions(bundle, registered_fields);
    prune_experimental_methods_inner(bundle, methods);
    for key in ["definitions", "$defs"] {
        if let Some(definitions) = bundle.get_mut(key).and_then(Value::as_object_mut) {
            remove_experimental_method_type_definitions_map(definitions, method_types);
        }
    }
}

fn filter_experimental_fields_in_root(
    schema: &mut Value,
    experimental_fields: &[&'static types::ExperimentalField],
) {
    let Some(title) = schema.get("title").and_then(Value::as_str) else {
        return;
    };
    let title = title.to_string();

    for field in experimental_fields {
        if title != field.type_name {
            continue;
        }
        remove_property_from_schema(schema, field.field_name);
    }
    constrain_stable_request(&title, schema);
    filter_experimental_login_variants(&title, schema);
    describe_stable_sandbox(&title, schema);
}

// Removing an experimental key does not exclude it from an open object.
// Mirror the runtime presence predicate, including explicit clear on list.
fn constrain_stable_request(name: &str, schema: &mut Value) {
    use serde_json::json;
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    match name {
        "ThreadStartParams" => {
            properties.insert("dynamicTools".into(), json!({"type": "null"}));
            properties.insert("projectId".into(), json!({"type": "null"}));
        }
        "ThreadMetadataUpdateParams" => {
            properties.insert("projectId".into(), json!({"type": "null"}));
        }
        "ThreadListParams" => {
            properties.insert("projectId".into(), Value::Bool(false));
        }
        "ThreadResumeParams" => {
            properties.insert("dynamicToolExecutor".into(), json!({"const": false}));
        }
        _ => {}
    }
}

fn filter_experimental_login_variants(name: &str, schema: &mut Value) {
    if !definition_matches_type(name, LOGIN_ACCOUNT_PARAMS) {
        return;
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(arms) = schema.get_mut(keyword).and_then(Value::as_array_mut) {
            retain_method_union_arms(arms, |arm| {
                arm.get("properties")
                    .and_then(|properties| properties.get(LOGIN_ACCOUNT_TAG))
                    .and_then(string_literal)
                    .is_none_or(|tag| !EXPERIMENTAL_LOGIN_ACCOUNT_TAGS.contains(&tag))
            });
        }
    }
}

fn describe_stable_sandbox(name: &str, schema: &mut Value) {
    if ["ThreadStartResponse", "ThreadResumeResponse", "ThreadForkResponse"]
        .iter()
        .any(|type_name| definition_matches_type(name, type_name))
        && let Some(description) = schema.pointer_mut("/properties/sandbox/description")
    {
        *description = "Legacy compatibility view. Use permissionProfile for the effective permissions.".into();
    }
}

fn filter_experimental_fields_in_definitions(
    bundle: &mut Value,
    experimental_fields: &[&'static types::ExperimentalField],
) {
    for key in ["definitions", "$defs"] {
        if let Some(definitions) = bundle.get_mut(key).and_then(Value::as_object_mut) {
            filter_experimental_fields_in_definitions_map(definitions, experimental_fields);
        }
    }
}

fn filter_experimental_fields_in_definitions_map(
    definitions: &mut Map<String, Value>,
    experimental_fields: &[&'static types::ExperimentalField],
) {
    for (def_name, def_schema) in definitions.iter_mut() {
        if def_name == "v2" {
            if let Some(namespace_defs) = def_schema.as_object_mut() {
                filter_experimental_fields_in_definitions_map(namespace_defs, experimental_fields);
            }
            continue;
        }

        for field in experimental_fields {
            if !definition_matches_type(def_name, field.type_name) {
                continue;
            }
            remove_property_from_schema(def_schema, field.field_name);
        }
        constrain_stable_request(def_name, def_schema);
        filter_experimental_login_variants(def_name, def_schema);
        describe_stable_sandbox(def_name, def_schema);
    }
}


fn definition_matches_type(def_name: &str, type_name: &str) -> bool {
    def_name == type_name || def_name.ends_with(&format!("::{type_name}"))
}

fn remove_property_from_schema(schema: &mut Value, field_name: &str) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove(field_name);
    }

    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|entry| entry.as_str() != Some(field_name));
    }

    if let Some(inner_schema) = schema.get_mut("schema") {
        remove_property_from_schema(inner_schema, field_name);
    }
    // Composition branches describe this same owning object, unlike nested
    // properties whose fields belong to different types.
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = schema.get_mut(keyword).and_then(Value::as_array_mut) {
            for branch in branches {
                remove_property_from_schema(branch, field_name);
            }
        }
    }
}

fn prune_experimental_methods_inner(value: &mut Value, experimental_methods: &HashSet<&str>) {
    // Filtering alternatives must not remove constraints from a conjunction.
    for keyword in ["oneOf", "anyOf"] {
        if let Some(items) = value.get_mut(keyword).and_then(Value::as_array_mut) {
            retain_method_union_arms(items, |item| {
                !is_experimental_method_variant(item, experimental_methods)
            });
        }
    }
    for_each_schema_child_mut(value, true, &mut |child| {
        prune_experimental_methods_inner(child, experimental_methods);
    });
}

fn retain_method_union_arms(items: &mut Vec<Value>, keep: impl FnMut(&Value) -> bool) {
    items.retain(keep);
    if items.is_empty() {
        // Draft 7 requires a nonempty array. A single false schema matches
        // nothing in either union form and leaves all sibling keywords intact.
        items.push(Value::Bool(false));
    }
}

fn is_experimental_method_variant(value: &Value, experimental_methods: &HashSet<&str>) -> bool {
    let Value::Object(map) = value else {
        return false;
    };
    let Some(properties) = map.get("properties").and_then(Value::as_object) else {
        return false;
    };
    let Some(method_schema) = properties.get("method").and_then(Value::as_object) else {
        return false;
    };

    if let Some(method) = method_schema.get("const").and_then(Value::as_str) {
        return experimental_methods.contains(method);
    }

    if let Some(values) = method_schema.get("enum").and_then(Value::as_array)
        && values.len() == 1
        && let Some(method) = values[0].as_str()
    {
        return experimental_methods.contains(method);
    }

    false
}

fn remove_experimental_method_type_definitions_map(
    definitions: &mut Map<String, Value>,
    experimental_type_names: &HashSet<String>,
) {
    let keys_to_remove: Vec<String> = definitions
        .keys()
        .filter(|def_name| {
            experimental_type_names
                .iter()
                .any(|type_name| definition_matches_type(def_name, type_name))
        })
        .cloned()
        .collect();
    for key in keys_to_remove {
        definitions.remove(&key);
    }

    for (name, value) in definitions.iter_mut() {
        if name != "v2" {
            continue;
        }
        if let Some(namespace_defs) = value.as_object_mut() {
            remove_experimental_method_type_definitions_map(
                namespace_defs,
                experimental_type_names,
            );
        }
    }
}

pub(super) fn strip_v1_client_request_variants_from_json_schema(schema: &mut Value) {
    let v1_methods: HashSet<&str> = V1_CLIENT_REQUEST_METHODS.iter().copied().collect();
    strip_method_variants_from_json_schema(schema, &v1_methods);
}

pub(super) fn strip_v1_server_notification_variants_from_json_schema(schema: &mut Value) {
    let methods: HashSet<&str> = SERVER_NOTIFICATION_METADATA
        .iter()
        .filter(|metadata| metadata.json_export_excluded)
        .map(|metadata| metadata.method)
        .collect();
    strip_method_variants_from_json_schema(schema, &methods);
}

fn strip_method_variants_from_json_schema(schema: &mut Value, methods_to_remove: &HashSet<&str>) {
    {
        let Some(root) = schema.as_object_mut() else {
            return;
        };
        let Some(Value::Array(variants)) = root.get_mut("oneOf") else {
            return;
        };
        retain_method_union_arms(variants, |variant| {
            !is_method_variant_in_set(variant, methods_to_remove)
        });
    }

    prune_unreachable_local_definitions(schema);
}

pub(in crate::export) fn prune_unreachable_local_definitions(schema: &mut Value) {
    let reachable = reachable_local_definitions(schema);
    for (key, names) in reachable {
        if let Some(definitions) = schema.get_mut(key).and_then(Value::as_object_mut) {
            definitions.retain(|name, _| names.contains(name));
        }
    }
}

fn is_method_variant_in_set(value: &Value, methods: &HashSet<&str>) -> bool {
    let Value::Object(map) = value else {
        return false;
    };
    let Some(properties) = map.get("properties").and_then(Value::as_object) else {
        return false;
    };
    let Some(method_schema) = properties.get("method") else {
        return false;
    };
    let Some(method) = string_literal(method_schema) else {
        return false;
    };
    methods.contains(method)
}

fn reachable_local_definitions(schema: &Value) -> [(&'static str, HashSet<String>); 2] {
    const KEYS: [&str; 2] = ["definitions", "$defs"];
    let mut reachable = KEYS.map(|key| (key, HashSet::new()));
    let mut queue = Vec::new();

    let collect = |value: &Value,
                   reachable: &mut [(&'static str, HashSet<String>); 2],
                   queue: &mut Vec<(&'static str, String)>| {
        let Some(reference) = value.get("$ref").and_then(Value::as_str) else {
            return;
        };
        for (key, names) in reachable {
            if let Some(name) = local_definition_name(reference, key)
                && !names.contains(name.as_ref())
            {
                let name = name.into_owned();
                names.insert(name.clone());
                queue.push((*key, name));
            }
        }
    };

    walk_schema(schema, false, &mut |child| collect(child, &mut reachable, &mut queue));
    while let Some((key, name)) = queue.pop() {
        if let Some(definition) = schema.get(key).and_then(|defs| defs.get(&name)) {
            walk_schema(definition, true, &mut |child| {
                collect(child, &mut reachable, &mut queue);
            });
        }
    }
    reachable
}

fn walk_schema(value: &Value, include_definitions: bool, visit: &mut impl FnMut(&Value)) {
    visit(value);
    for_each_schema_child(value, include_definitions, &mut |child| {
        walk_schema(child, include_definitions, visit);
    });
}
