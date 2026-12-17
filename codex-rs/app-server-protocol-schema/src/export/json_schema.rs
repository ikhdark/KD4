//! JSON schema normalization, experimental filtering, and canonical serialization.

use super::EXPERIMENTAL_LOGIN_ACCOUNT_TAGS;
use super::GeneratedSchema;
use super::JSON_V1_ALLOWLIST;
use super::LOGIN_ACCOUNT_PARAMS;
use super::LOGIN_ACCOUNT_TAG;
use super::ensure_dir;
use super::generate_json_schema;
use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types as types;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use types::schema_support::RawSchemaEntry;
use types::schema_support::SERVER_NOTIFICATION_METADATA;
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

/// Remove non-validation titles only from schema nodes for equivalence checks.
/// Literal instance values in defaults, examples, const and enum stay untouched.
pub(super) fn remove_schema_titles(value: &mut Value) {
    let Some(map) = value.as_object_mut() else { return; };
    map.remove("title");
    for keyword in SCHEMA_MAP_KEYWORDS.iter().copied().chain(["definitions", "$defs"]) {
        if let Some(children) = map.get_mut(keyword).and_then(Value::as_object_mut) {
            for child in children.values_mut() { remove_schema_titles(child); }
        }
    }
    for keyword in SCHEMA_VALUE_KEYWORDS {
        if let Some(child) = map.get_mut(*keyword) {
            if let Some(children) = child.as_array_mut() {
                for child in children { remove_schema_titles(child); }
            } else { remove_schema_titles(child); }
        }
    }
}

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

const V1_CLIENT_REQUEST_METHODS: &[&str] =
    &["getConversationSummary", "gitDiffToRemote", "getAuthStatus"];

pub(super) fn filter_experimental_schema_with_metadata(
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
    filter_experimental_login_variants(&title, schema);
    describe_stable_sandbox(&title, schema);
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

fn constrain_timing_contract(name: &str, schema: &mut Value) {
    use codex_protocol::protocol::TurnTimingExclusive;
    use codex_protocol::protocol::TurnTimingGenerationPurpose;
    use serde_json::json;
    use std::sync::LazyLock;

    // Derive the vocabulary from the exclusive bucket fields. The wire name
    // used in intervals omits the bucket's duration-unit suffix.
    static PHASE_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
        schemars::schema_for!(TurnTimingExclusive)
            .schema
            .object
            .unwrap_or_else(|| unreachable!("exclusive timing buckets are an object"))
            .properties
            .keys()
            .map(|name| name.strip_suffix("Ns").unwrap_or_else(|| unreachable!("exclusive bucket ends in Ns")).to_owned())
            .collect()
    });
    static PURPOSE_COUNT: LazyLock<usize> = LazyLock::new(|| {
        schemars::schema_for!(TurnTimingGenerationPurpose)
            .schema
            .enum_values
            .unwrap_or_else(|| unreachable!("timing generation purposes have a finite wire enum"))
            .len()
    });

    match name {
        "TurnTimingActivityInterval" => {
            schema["properties"]["phase"]["enum"] = json!(&*PHASE_NAMES);
        }
        "TurnTimingActivitySummary" => {
            schema["properties"]["exclusiveNs"]["propertyNames"] = json!({"enum": &*PHASE_NAMES});
            schema["properties"]["unionsNs"]["propertyNames"] = json!({"enum": [
                "modelActive", "toolActive", "processInFlight", "interactiveWait",
                "compaction", "planning", "modelProcessOverlap", "modelToolOverlap"
            ]});
        }
        "TurnTimingCounters" => {
            schema["properties"]["purposeAggregates"]["maxItems"] = json!(*PURPOSE_COUNT);
        }
        "TurnTimingToolClosure" => {
            // Draft-07 can rule out absent/zero counts, but cannot compare
            // counts to acceptedCount. The measured ledger reconciles each call.
            schema["allOf"] = json!([
                {
                    "if": {
                        "required": ["measurementAvailable"],
                        "properties": {"measurementAvailable": {"const": false}}
                    },
                    "then": {"properties": {"complete": {"const": false}}}
                },
                {
                    "if": {
                        "required": ["acceptedCount", "complete"],
                        "properties": {
                            "acceptedCount": {"minimum": 1},
                            "complete": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["timingPairedCount", "terminalCount", "persistedCount"],
                        "properties": {
                            "timingPairedCount": {"minimum": 1},
                            "terminalCount": {"minimum": 1},
                            "persistedCount": {"minimum": 1},
                            "duplicateCallIdCount": {"const": 0},
                            "duplicateAcceptanceCount": {"const": 0},
                            "duplicateTimingCount": {"const": 0},
                            "duplicatePersistenceCount": {"const": 0},
                            "orphanTimingCount": {"const": 0},
                            "orphanPersistenceCount": {"const": 0},
                            "overflowCount": {"const": 0},
                            "unresolvedCalls": {"maxItems": 0},
                            "orphanCalls": {"maxItems": 0}
                        }
                    }
                }
            ]);
        }
        _ => {}
    }
}

fn wrap_property(object: &mut Map<String, Value>, field: &str, assertion: Value) {
    if let Some(property) = object.get_mut("properties").and_then(|props| props.get_mut(field)) {
        *property = serde_json::json!({ "allOf": [property.take(), assertion] });
    }
}

fn constrain_thread_contract(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;

    let history_free_thread = json!({ "properties": { "turns": { "maxItems": 0 } } });
    match name {
        "ThreadCommandOutputReadResponse" => {
            object.insert("if".into(), json!({
                "required": ["status"],
                "properties": {"status": {"not": {"const": "available"}}}
            }));
            object.insert("then".into(), json!({
                "properties": {"dataBase64": {"type": "null"}}
            }));
        }
        "Turn" => {
            object.insert("allOf".into(), json!([
                {
                    "if": { "required": ["status"], "properties": {
                        "status": { "not": { "const": "failed" } }
                    } },
                    "then": { "properties": { "error": { "type": "null" } } }
                },
                {
                    "if": { "required": ["itemsView"], "properties": {
                        "itemsView": { "const": "notLoaded" }
                    } },
                    "then": { "properties": { "items": { "maxItems": 0 } } }
                }
            ]));
        }
        "ThreadMetadataUpdateResponse" | "ThreadStartedNotification"
        | "ThreadUnarchiveResponse" | "ThreadStartResponse" | "ThreadSearchResult" => {
            wrap_property(object, "thread", history_free_thread);
            return;
        }
        _ => {}
    }

    match name {
        "ThreadListResponse" | "ThreadSearchResponse" | "ThreadTurnsListResponse"
        | "ThreadItemsListResponse" | "TurnsPage" | "ThreadLoadedListResponse" => {
            // Page responses always emit cursor keys, including terminal nulls.
            let loaded = name == "ThreadLoadedListResponse";
            let filtered = matches!(name, "ThreadListResponse" | "ThreadSearchResponse");
            let mut empty = Map::new();
            if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
                required.push(json!("nextCursor"));
                if !loaded {
                    required.push(json!("backwardsCursor"));
                }
            }
            if !loaded {
                empty.insert("backwardsCursor".into(), json!({"type": "null"}));
            }
            if !filtered {
                empty.insert("nextCursor".into(), json!({"type": "null"}));
            }
            object.insert("if".into(), json!({
                "required": ["data"], "properties": { "data": { "maxItems": 0 } }
            }));
            object.insert("then".into(), json!({
                "properties": empty
            }));
            match name {
                "ThreadListResponse" => {
                    wrap_property(object, "data", json!({ "items": history_free_thread }));
                }
                "ThreadSearchResponse" => {
                    wrap_property(object, "data", json!({
                        "items": { "properties": { "thread": history_free_thread } }
                    }));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn constrain_path_contract(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;

    // Shape only: the selected runtime still owns its platform rules and
    // normalizes native paths. POSIX, drive-rooted, UNC and device paths are
    // permitted here; a drive-relative path is never absolute on either OS.
    const ABSOLUTE: &str = r"^(?:/|[A-Za-z]:[\\/]|\\\\(?:[^\\/]+)[\\/](?:[^\\/]+))";
    let fields: &[&str] = match name {
        "ThreadStartParams" | "ThreadResumeParams" | "ThreadForkParams" | "TurnStartParams" => {
            wrap_property(object, "runtimeWorkspaceRoots", json!({
                "items": { "pattern": ABSOLUTE }
            }));
            return;
        }
        "SelectedCapabilityRoot" => &["path"],
        "InitializeResponse" => &["codexHome"],
        "ServerPackageLayout" => &["packageDir", "binDir", "resourcesDir", "pathDir"],
        "ServerRuntimeInfo" => &["executablePath", "expectedLocalBinaryPath"],
        "ProjectRoot" => &["path"],
        "PermissionsRequestApprovalParams" => {
            wrap_property(object, "cwdUri", json!({"format": "uri", "pattern": "^[Ff][Ii][Ll][Ee]:"}));
            &["cwd"]
        }
        "ThreadBackgroundTerminal" => &["cwd"],
        "ConfigWriteResponse" => &["filePath"],
        _ => return,
    };
    let shape = json!({
        "pattern": ABSOLUTE,
        "not": {
            "type": "string",
            "anyOf": [
                { "pattern": r"^/(?:[\s\S]*/)?\.{1,2}(?:/|$)" },
                {
                    "pattern": r"^(?:[A-Za-z]:[\\/]|\\\\)(?:[\s\S]*[\\/])?\.{1,2}(?:[\\/]|$)",
                    "not": { "pattern": r"^\\\\\?\\" }
                }
            ]
        }
    });
    for field in fields {
        wrap_property(object, field, shape.clone());
    }
}

fn reject_mismatched_output_tags(object: &mut Map<String, Value>) {
    // Keep the original oneOf and each variant's fields visible to generators.
    // A validator evaluating the conditional first rejects a mismatched tag
    // without visiting the potentially large output array.
    let Some(variants) = object.get_mut("oneOf").and_then(Value::as_array_mut) else {
        return;
    };
    for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
        let tag = variant.get("properties").and_then(|p| p.get("type"));
        let Some(tag) = tag.and_then(|tag| {
            tag.get("const").and_then(Value::as_str).or_else(|| {
                let values = tag.get("enum")?.as_array()?;
                (values.len() == 1).then(|| values[0].as_str()).flatten()
            })
        }) else {
            continue;
        };
        if matches!(tag, "function_call_output" | "custom_tool_call_output") {
            let check = serde_json::json!({
                "required": ["type"], "properties": { "type": { "const": tag } }
            });
            variant.insert("if".into(), check);
            variant.insert("else".into(), Value::Bool(false));
        }
    }
}

fn constrain_embedded_schema(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;

    // This portable check applies to the shared type vocabulary across the
    // supported drafts. The runtime compiles the embedded schema in its own
    // dialect, including subschemas and references; the envelope does not.
    fn shape() -> Value {
        let kind = json!({"enum": ["array", "boolean", "integer", "null", "number", "object", "string"]});
        json!({"properties": {"type": {"anyOf": [
            &kind,
            {"type": "array", "minItems": 1, "uniqueItems": true, "items": &kind}
        ]}}})
    }
    match name {
        "TurnStartParams" => wrap_property(object, "outputSchema", shape()),
        "DynamicToolFunctionSpec" => wrap_property(object, "inputSchema", shape()),
        "DynamicToolSpec" | "DynamicToolNamespaceTool" => {
            if let Some(variants) = object.get_mut("oneOf").and_then(Value::as_array_mut) {
                for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
                    wrap_property(variant, "inputSchema", shape());
                }
            }
        }
        _ => {}
    }
}

// MCP inventory goes through protocol conversion. Tool result blocks instead
// carry rmcp's original resource links, including its unsigned byte counts.
fn constrain_mcp_contract(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;

    match name {
        "Tool" => {
            wrap_property(object, "inputSchema", json!({"type": "object"}));
            wrap_property(object, "outputSchema", json!({"type": ["object", "null"]}));
        }
        "McpToolContentBlock" => {
            let Some(variants) = object.get_mut("oneOf").and_then(Value::as_array_mut) else {
                return;
            };
            for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(fields) = variant.get_mut("properties").and_then(Value::as_object_mut)
                    && fields.get("type").and_then(string_literal) == Some("resource_link")
                {
                    fields.insert("uri".into(), json!({"type": "string"}));
                    fields.insert("size".into(), json!({
                        "type": ["integer", "null"], "format": "uint64",
                        "minimum": 0, "maximum": u64::MAX
                    }));
                    variant.insert("description".into(), "Resource link returned by an MCP tool.".into());
                }
                wrap_property(variant, "annotations", json!({"properties": {
                    "audience": {"type": ["array", "null"], "items": {"enum": ["user", "assistant"]}},
                    "priority": {"type": ["number", "null"], "minimum": 0, "maximum": 1},
                    "lastModified": {"type": ["string", "null"]}
                }}));
            }
        }
        _ => {}
    }
}

/// Add relationships between fields that Schemars cannot infer from Rust field types.
fn constrain_app_server_object(name: &str, schema: &mut Value) {
    constrain_timing_contract(name, schema);
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    constrain_thread_contract(name, object);
    constrain_path_contract(name, object);
    constrain_embedded_schema(name, object);
    constrain_mcp_contract(name, object);
    use serde_json::json;

    match name {
        "ProcessSpawnParams" => {
            object.insert("if".into(), json!({
                "required": ["size"], "properties": {"size": {"type": "object"}}
            }));
            object.insert("then".into(), json!({
                "required": ["tty"], "properties": {"tty": {"const": true}}
            }));
        }
        "CommandExecWriteParams" | "ProcessWriteStdinParams" => {
            // Empty bytes are valid. Only null and omission mean no delta.
            object.insert("anyOf".into(), json!([
                {"required": ["deltaBase64"], "properties": {"deltaBase64": {"type": "string"}}},
                {"required": ["closeStdin"], "properties": {"closeStdin": {"const": true}}}
            ]));
        }
        "PluginShareTarget" => {
            wrap_property(object, "principalType", json!({"enum": ["user", "group"]}));
        }
        "PluginShareSaveParams" => {
            object.insert("if".into(), json!({
                "required": ["remotePluginId"], "properties": {"remotePluginId": {"type": "string"}}
            }));
            object.insert("then".into(), json!({"properties": {
                "discoverability": {"type": "null"}, "shareTargets": {"type": "null"}
            }}));
        }
        "CancelLoginAccountParams" => {
            // Uuid::parse_str accepts simple, hyphenated, braced and URN spellings.
            let uuid = "[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}";
            wrap_property(object, "loginId", json!({
                "pattern": format!(r"^(?:[0-9a-fA-F]{{32}}|{uuid}|\{{{uuid}\}}|[Uu][Rr][Nn]:[Uu][Uu][Ii][Dd]:{uuid})$"),
                "not": {"pattern": r"\s"}
            }));
        }
        _ => {}
    }
    if name == "ResponseItem" {
        reject_mismatched_output_tags(object);
    }
    let conflicts: &[(&str, &str)] = match name {
        "ThreadListParams" => &[("parentThreadId", "ancestorThreadId")],
        "FuzzyFileSearchResponse" => {
            use serde_json::json;

            let reasons = ["incompletenessReasons", "incompletenessDetails"].map(|field| json!({
                "required": ["walkComplete", field],
                "properties": {"walkComplete": {"const": true}, (field): {"minItems": 1, "type": "array"}}
            }));
            let counts = ["scannedFileCount", "totalMatchCount"].map(|field| json!({
                "required": ["files", field],
                "properties": {"files": {"minItems": 1}, (field): {"const": 0}}
            }));
            let any_of: Vec<_> = reasons.into_iter().chain(counts).collect();
            object.insert("not".into(), json!({"anyOf": any_of}));
            return;
        }
        "InstalledApp" => {
            object.insert("if".into(), serde_json::json!({
                "required": ["callable"],
                "properties": {"callable": {"const": true}}
            }));
            object.insert("then".into(), serde_json::json!({
                "required": ["enabled"],
                "properties": {"enabled": {"const": true}}
            }));
            return;
        }
        "ExperimentalFeature" => {
            object.insert("if".into(), serde_json::json!({
                "required": ["stage"],
                "properties": { "stage": { "not": { "const": "beta" } } }
            }));
            object.insert("then".into(), serde_json::json!({
                "properties": {
                    "announcement": { "type": "null" },
                    "description": { "type": "null" },
                    "displayName": { "type": "null" }
                }
            }));
            return;
        }
        "ByteRange" => {
            if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
                for (field, description) in [
                    ("start", "Inclusive UTF-8 byte offset into the parent text."),
                    ("end", "Exclusive UTF-8 byte offset into the parent text. Queue admission checks ordering, bounds and UTF-8 character boundaries; Draft-07 checks the shape only."),
                ] {
                    if let Some(Value::Object(property)) = properties.get_mut(field) {
                        property.insert("description".into(), description.into());
                    }
                }
            }
            return;
        }
        "HookRunSummary" | "HookCompletedRunSummary" | "HookMetadata" | "SkillMetadata" | "SkillInterface" => {
            let fields: &[&str] = match name {
                "HookRunSummary" | "HookCompletedRunSummary" | "HookMetadata" => &["sourcePath"],
                "SkillMetadata" => &["path"],
                _ => &["iconLarge", "iconSmall"],
            };
            // Conjoin at the record level so Draft-07 never ignores a
            // keyword next to a $ref, and field references keep their types.
            let shape = serde_json::json!({
                "pattern": r"^(?:/|[A-Za-z]:[\\/]|\\\\[^\\/]+(?:[\\/][^\\/]+|$))",
                "not": {
                    "type": "string",
                    "anyOf": [
                        { "pattern": r"^/(?:[\s\S]*/)?\.{1,2}(?:/|$)" },
                        {
                            "pattern": r"^(?:[A-Za-z]:[\\/]|\\\\)(?:[\s\S]*[\\/])?\.{1,2}(?:[\\/]|$)",
                            "not": { "pattern": r"^\\\\\?\\" }
                        }
                    ]
                },
                "description": "Absolute output path without ordinary dot segments. The producer normalizes paths on its native platform and preserves native verbatim syntax."
            });
            let properties = fields.iter().map(|field| (field.to_string(), shape.clone()))
                .collect::<Map<String, Value>>();
            if let Some(assertions) = object.entry("allOf").or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
            {
                assertions.push(serde_json::json!({ "properties": properties }));
            }
            return;
        }
        "FileSystemSandboxEntry_for_AbsolutePathBuf"
        | "FileSystemSandboxEntry_for_PathUri"
        | "V2FileSystemSandboxEntry" => {
            object.insert("if".into(), serde_json::json!({
                "required": ["path"],
                "properties": { "path": {
                    "type": "object",
                    "required": ["type"],
                    "properties": { "type": { "const": "glob_pattern" } }
                } }
            }));
            object.insert("then".into(), serde_json::json!({
                "properties": { "access": { "const": "deny" } }
            }));
            return;
        }
        _ => return,
    };
    let conflicting_options = conflicts
        .iter()
        .map(|&(left, right)| {
            serde_json::json!({
                "required": [left, right],
                "properties": {
                    (left): { "not": { "type": "null" } },
                    (right): { "not": { "type": "null" } }
                }
            })
        })
        .collect::<Vec<_>>();
    object.insert("not".into(), serde_json::json!({ "anyOf": conflicting_options }));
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

pub(super) fn write_json_schema<T: JsonSchema>(out_dir: &Path, name: &str) -> Result<()> {
    let schema = generate_json_schema::<T>(name)?;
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

fn strip_v1_client_request_variants_from_json_schema(schema: &mut Value) {
    let v1_methods: HashSet<&str> = V1_CLIENT_REQUEST_METHODS.iter().copied().collect();
    strip_method_variants_from_json_schema(schema, &v1_methods);
}

fn strip_v1_server_notification_variants_from_json_schema(schema: &mut Value) {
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

pub(super) fn prune_unreachable_local_definitions(schema: &mut Value) {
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

fn variant_definition_name(base: &str, variant: &Value) -> Option<String> {
    if let Some(props) = variant.get("properties").and_then(Value::as_object) {
        if let Some(method_literal) = literal_from_property(props, "method") {
            let pascal = to_pascal_case(method_literal);
            return Some(match base {
                "ClientRequest" | "ServerRequest" => format!("{pascal}Request"),
                "ClientNotification" | "ServerNotification" => format!("{pascal}Notification"),
                _ => format!("{pascal}{base}"),
            });
        }

        if let Some(type_literal) = literal_from_property(props, "type") {
            let pascal = to_pascal_case(type_literal);
            return Some(match base {
                "EventMsg" => format!("{pascal}EventMsg"),
                _ => format!("{pascal}{base}"),
            });
        }

        // Special-path variants may share a required `kind` and also carry
        // optional fields. Use the literal rather than the shared field name.
        if base == "V2FileSystemSpecialPath"
            && let Some(kind) = literal_from_property(props, "kind")
        {
            return Some(format!("{}{base}", to_pascal_case(kind)));
        }

        if props.len() == 1
            && let Some(key) = props.keys().next()
        {
            let pascal = props
                .get(key)
                .and_then(string_literal)
                .map(to_pascal_case)
                .unwrap_or_else(|| to_pascal_case(key));
            return Some(format!("{pascal}{base}"));
        }
    }

    if let Some(required) = variant.get("required").and_then(Value::as_array)
        && required.len() == 1
        && let Some(key) = required[0].as_str()
    {
        let pascal = to_pascal_case(key);
        return Some(format!("{pascal}{base}"));
    }

    None
}

fn literal_from_property<'a>(props: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    props.get(key).and_then(string_literal)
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

pub(super) fn annotate_schema(value: &mut Value, base: Option<&str>) {
    match value {
        Value::Object(map) => annotate_object(map, base),
        Value::Array(items) => {
            for item in items {
                annotate_schema(item, base);
            }
        }
        _ => {}
    }
}

fn annotate_object(map: &mut Map<String, Value>, base: Option<&str>) {
    let owner = map.get("title").and_then(Value::as_str).map(str::to_owned);
    if let Some(owner) = owner.as_deref()
        && let Some(Value::Object(props)) = map.get_mut("properties")
    {
        set_discriminator_titles(props, owner);
    }

    if let Some(Value::Array(variants)) = map.get_mut("oneOf") {
        annotate_variant_list(variants, base);
    }
    if let Some(Value::Array(variants)) = map.get_mut("anyOf") {
        annotate_variant_list(variants, base);
    }

    if let Some(Value::Object(defs)) = map.get_mut("definitions") {
        for (name, schema) in defs.iter_mut() {
            annotate_schema(schema, Some(name.as_str()));
        }
    }

    if let Some(Value::Object(defs)) = map.get_mut("$defs") {
        for (name, schema) in defs.iter_mut() {
            annotate_schema(schema, Some(name.as_str()));
        }
    }

    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for value in props.values_mut() {
            annotate_schema(value, base);
        }
    }

    if let Some(items) = map.get_mut("items") {
        annotate_schema(items, base);
    }

    if let Some(additional) = map.get_mut("additionalProperties") {
        annotate_schema(additional, base);
    }

    for (key, child) in map.iter_mut() {
        match key.as_str() {
            "oneOf"
            | "anyOf"
            | "definitions"
            | "$defs"
            | "properties"
            | "items"
            | "additionalProperties" => {}
            "patternProperties" | "dependentSchemas" | "dependencies" => {
                if let Some(schemas) = child.as_object_mut() {
                    for schema in schemas.values_mut() { annotate_schema(schema, base); }
                }
            }
            "allOf" | "not" | "if" | "then" | "else" | "contains" | "propertyNames"
            | "additionalItems" | "unevaluatedProperties" | "unevaluatedItems" | "prefixItems"
            | "contentSchema" | "schema" => annotate_schema(child, base),
            _ => {}
        }
    }
}

fn annotate_variant_list(variants: &mut [Value], base: Option<&str>) {
    let mut seen = HashSet::new();

    for variant in variants.iter() {
        if let Some(name) = variant_title(variant) {
            seen.insert(name.to_owned());
        }
    }

    for variant in variants.iter_mut() {
        let mut variant_name = variant_title(variant).map(str::to_owned);

        if variant_name.is_none()
            && let Some(base_name) = base
            && let Some(name) = variant_definition_name(base_name, variant)
        {
            let candidate = name.clone();
            if seen.contains(&candidate) {
                let collision_key = variant_title_collision_key(base_name, &name, variant);
                panic!(
                    "Variant title naming collision detected: {collision_key} (generated name: {name})"
                );
            }
            if let Some(obj) = variant.as_object_mut() {
                obj.insert("title".into(), Value::String(candidate.clone()));
            }
            seen.insert(candidate.clone());
            variant_name = Some(candidate);
        }

        if let Some(name) = variant_name.as_deref()
            && let Some(obj) = variant.as_object_mut()
            && let Some(Value::Object(props)) = obj.get_mut("properties")
        {
            set_discriminator_titles(props, name);
        }

        annotate_schema(variant, base);
    }
}

fn variant_title_collision_key(base: &str, generated_name: &str, variant: &Value) -> String {
    let mut parts = vec![
        format!("base={base}"),
        format!("generated={generated_name}"),
    ];

    if let Some(props) = variant.get("properties").and_then(Value::as_object) {
        for key in DISCRIMINATOR_KEYS {
            if let Some(value) = literal_from_property(props, key) {
                parts.push(format!("{key}={value}"));
            }
        }
        for (key, value) in props {
            if DISCRIMINATOR_KEYS.contains(&key.as_str()) {
                continue;
            }
            if let Some(literal) = string_literal(value) {
                parts.push(format!("literal:{key}={literal}"));
            }
        }

        if props.len() == 1
            && let Some(key) = props.keys().next()
        {
            parts.push(format!("only_property={key}"));
        }
    }

    if let Some(required) = variant.get("required").and_then(Value::as_array)
        && required.len() == 1
        && let Some(key) = required[0].as_str()
    {
        parts.push(format!("required_only={key}"));
    }

    if parts.len() == 2 {
        parts.push(format!("variant={variant}"));
    }

    parts.join("|")
}

const DISCRIMINATOR_KEYS: &[&str] = &["type", "method", "mode", "status", "role", "reason"];

fn set_discriminator_titles(props: &mut Map<String, Value>, owner: &str) {
    for key in DISCRIMINATOR_KEYS {
        if let Some(prop_schema) = props.get_mut(*key)
            && string_literal(prop_schema).is_some()
            && let Value::Object(prop_obj) = prop_schema
        {
            if prop_obj.contains_key("title") {
                continue;
            }
            let suffix = to_pascal_case(key);
            prop_obj.insert("title".into(), Value::String(format!("{owner}{suffix}")));
        }
    }
}

fn variant_title(value: &Value) -> Option<&str> {
    value
        .as_object()
        .and_then(|obj| obj.get("title"))
        .and_then(Value::as_str)
}

fn to_pascal_case(input: &str) -> String {
    let mut result = String::new();
    let mut capitalize_next = true;

    for c in input.chars() {
        if c == '_' || c == '-' {
            capitalize_next = true;
            continue;
        }

        if capitalize_next {
            result.extend(c.to_uppercase());
            capitalize_next = false;
        } else {
            result.push(c);
        }
    }

    result
}

