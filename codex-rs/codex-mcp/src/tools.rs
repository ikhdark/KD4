//! MCP tool metadata, filtering, schema shaping, and name normalization.
//!
//! Raw MCP tool identities must be preserved for protocol calls, while
//! model-visible tool names must be sanitized, deduplicated, and kept within API
//! limits. This module owns that translation as well as the shared [`ToolInfo`]
//! type and helpers that adjust tool schemas before exposing them to the model.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_config::McpServerConfig;
use codex_protocol::ToolName;
use codex_utils_string::sha1_hex;
use rmcp::model::Tool;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value as JsonValue;
use tracing::warn;

use crate::mcp::LEGACY_MCP_TOOL_NAME_PREFIX;
use crate::mcp::MCP_TOOL_NAME_DELIMITER;

pub(crate) const MCP_TOOLS_CACHE_WRITE_DURATION_METRIC: &str =
    "codex.mcp.tools.cache_write.duration_ms";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// Raw MCP server name used for routing the tool call.
    pub server_name: String,
    /// Whether calls routed to this server may run in parallel.
    #[serde(default)]
    pub supports_parallel_tool_calls: bool,
    /// MCP server origin used for telemetry and diagnostics, when known.
    #[serde(default)]
    pub server_origin: Option<String>,
    /// Model-visible tool name used in Responses API tool declarations.
    #[serde(rename = "tool_name", alias = "callable_name")]
    pub callable_name: String,
    /// Model-visible namespace used for deferred tool loading.
    #[serde(rename = "tool_namespace", alias = "callable_namespace")]
    pub callable_namespace: String,
    /// Model-visible namespace description.
    // Keep the old serialized field name readable for cached ToolInfo values.
    #[serde(default, alias = "connector_description")]
    pub namespace_description: Option<String>,
    /// Raw MCP tool definition; `tool.name` is sent back to the MCP server.
    pub tool: Tool,
    pub connector_id: Option<String>,
    pub connector_name: Option<String>,
    #[serde(default)]
    pub plugin_display_names: Vec<String>,
}

impl ToolInfo {
    pub fn canonical_tool_name(&self) -> ToolName {
        ToolName::namespaced(self.callable_namespace.clone(), self.callable_name.clone())
    }
}

pub fn declared_openai_file_input_param_names(
    meta: Option<&Map<String, JsonValue>>,
) -> Vec<String> {
    let Some(meta) = meta else {
        return Vec::new();
    };

    meta.get(META_OPENAI_FILE_PARAMS)
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// A tool is allowed to be used if both are true:
/// 1. enabled is None (no allowlist is set) or the tool is explicitly enabled.
/// 2. The tool is not explicitly disabled.
#[derive(Default, Clone)]
pub(crate) struct ToolFilter {
    pub(crate) enabled: Option<HashSet<String>>,
    pub(crate) disabled: HashSet<String>,
}

impl ToolFilter {
    pub(crate) fn from_config(cfg: &McpServerConfig) -> Self {
        let enabled = cfg
            .enabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>());
        let disabled = cfg
            .disabled_tools
            .as_ref()
            .map(|tools| tools.iter().cloned().collect::<HashSet<_>>())
            .unwrap_or_default();

        Self { enabled, disabled }
    }

    pub(crate) fn allows(&self, tool_name: &str) -> bool {
        if let Some(enabled) = &self.enabled
            && !enabled.contains(tool_name)
        {
            return false;
        }

        !self.disabled.contains(tool_name)
    }
}

/// Returns the model-visible view of a tool while preserving the raw metadata used by execution.
/// Declared file parameters are presented as local file paths; execution later uploads those files
/// and replaces the paths with the uploaded-file objects expected by the app.
pub(crate) fn tool_with_model_visible_input_schema(tool: &Tool) -> Option<Tool> {
    let file_params = declared_openai_file_input_param_names(tool.meta.as_deref());
    if file_params.is_empty() {
        return Some(tool.clone());
    }

    let mut tool = tool.clone();
    let mut input_schema = JsonValue::Object(tool.input_schema.as_ref().clone());
    if !rewrite_input_schema_for_local_file_paths(&mut input_schema, &file_params) {
        return None;
    }
    if let JsonValue::Object(input_schema) = input_schema {
        tool.input_schema = Arc::new(input_schema);
    }
    Some(tool)
}

pub(crate) fn filter_tools(tools: Vec<ToolInfo>, filter: &ToolFilter) -> Vec<ToolInfo> {
    tools
        .into_iter()
        .filter(|tool| filter.allows(&tool.tool.name))
        .collect()
}

/// Returns MCP tools with model-visible names normalized.
///
/// Raw MCP server/tool names are kept on each [`ToolInfo`] for protocol calls, while
/// `callable_namespace` / `callable_name` are sanitized and, when necessary, hashed so
/// every model-visible name is unique and <= 64 bytes.
///
/// When `prefix_mcp_tool_names` is true, the historical `mcp__` namespace
/// prefix is added without restoring the old trailing `__` namespace suffix.
pub(crate) fn normalize_tools_for_model_with_prefix<I>(
    tools: I,
    prefix_mcp_tool_names: bool,
) -> Vec<ToolInfo>
where
    I: IntoIterator<Item = ToolInfo>,
{
    let mut raw = std::collections::BTreeMap::<String, Option<ToolInfo>>::new();
    for tool in tools {
        let identity = format!(
            "{}\0{}\0{}\0{}\0{}",
            tool.server_name,
            tool.callable_namespace,
            tool.connector_id.as_deref().unwrap_or_default(),
            tool.callable_name,
            tool.tool.name
        );
        match raw.entry(identity) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(tool));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry
                    .get()
                    .as_ref()
                    .is_some_and(|previous| previous != &tool)
                {
                    entry.insert(None);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    for (raw_tool_identity, tool) in raw {
        let Some(mut tool) = tool else {
            warn!(identity = ?raw_tool_identity, "quarantining conflicting MCP tool definitions");
            continue;
        };
        let raw_namespace_identity = format!(
            "{}\0{}\0{}",
            tool.server_name,
            tool.callable_namespace,
            tool.connector_id.as_deref().unwrap_or_default()
        );
        let sanitized_namespace = legacy_callable_identifier(&tool.callable_namespace);
        let mut namespace =
            callable_namespace_with_prefix(&sanitized_namespace, prefix_mcp_tool_names);
        // Hash lossy identities even in singleton catalogs. Adding another
        // connector must never change an existing callable name.
        if sanitized_namespace != tool.callable_namespace
            || tool.callable_namespace != tool.server_name
            || tool.connector_id.is_some()
        {
            namespace = append_namespace_hash_suffix(&namespace, &raw_namespace_identity);
        }
        let mut name = legacy_callable_identifier(&tool.callable_name);
        if name != tool.callable_name || tool.callable_name != tool.tool.name {
            name = append_hash_suffix(&name, &raw_tool_identity);
        }
        if namespace.len() + name.len() + MCP_TOOL_NAME_DELIMITER.len() > MAX_TOOL_NAME_LENGTH {
            (namespace, name) = fit_callable_parts_with_hash(
                &namespace,
                &name,
                &raw_tool_identity,
                MCP_TOOL_NAME_DELIMITER.len(),
            );
        }
        tool.callable_namespace = namespace;
        tool.callable_name = name;
        candidates.push(tool);
    }
    // A native identifier can deliberately equal a generated alias. Quarantine
    // the ambiguous identity instead of redirecting old code or reallocating it.
    let mut counts = HashMap::<ToolName, usize>::new();
    for tool in &candidates {
        *counts.entry(tool.canonical_tool_name()).or_default() += 1;
    }
    candidates.retain(|tool| {
        let valid = counts[&tool.canonical_tool_name()] == 1;
        if !valid {
            warn!(name = %tool.canonical_tool_name(), "quarantining ambiguous MCP callable name");
        }
        valid
    });
    candidates
}

// Keep existing durable dispatch names and JS aliases stable. The raw
// identity is hashed separately whenever this stricter projection is lossy.
fn legacy_callable_identifier(name: &str) -> String {
    if name.is_empty() {
        return "_".into();
    }
    name.chars().map(|ch| {
        if ch.is_ascii_alphanumeric() || ch == '_' { ch } else { '_' }
    }).collect()
}

const MAX_TOOL_NAME_LENGTH: usize = 64;
const CALLABLE_NAME_HASH_LEN: usize = 12;
const META_OPENAI_FILE_PARAMS: &str = "openai/fileParams";

const FILE_PATH_GUIDANCE: &str = "Path to the file to upload, relative to the primary execution environment's working directory. Absolute paths and parent-directory (`..`) components are not allowed.";
const FILE_PATHS_GUIDANCE: &str = "Paths to the files to upload, relative to the primary execution environment's working directory. Absolute paths and parent-directory (`..`) components are not allowed.";
const MAX_INLINE_FILE_SCHEMA_REFS: usize = 256;

struct FileSchemaRefs<'a> {
    document: &'a JsonValue,
    active: Vec<*const JsonValue>,
    resources: Vec<&'a JsonValue>,
    remaining: usize,
    unsupported: bool,
}

impl<'a> FileSchemaRefs<'a> {
    fn with_local_ref<T>(
        &mut self,
        reference: &str,
        rewrite: impl FnOnce(&mut Self, &'a JsonValue) -> T,
    ) -> Option<T> {
        let fragment = reference.strip_prefix('#')?;
        // Decoding the fragment preserves literal '+' and JSON Pointer '~' escapes.
        let pointer = if fragment.contains('%') {
            let mut decoded = Vec::with_capacity(fragment.len());
            let mut bytes = fragment.as_bytes().iter().copied();
            while let Some(byte) = bytes.next() {
                decoded.push(if byte == b'%' {
                    ((bytes.next()? as char).to_digit(16)? * 16
                        + (bytes.next()? as char).to_digit(16)?) as u8
                } else {
                    byte
                });
            }
            String::from_utf8(decoded).ok()?
        } else {
            fragment.to_owned()
        };
        // Resolve only this resource. Never fetch external schemas.
        let resource = self.resources.last().copied().unwrap_or(self.document);
        let target = if pointer.is_empty() || pointer.starts_with('/') {
            local_schema_pointer(resource, &pointer)?
        } else {
            let mut budget = MAX_INLINE_FILE_SCHEMA_REFS;
            let mut result = None;
            if !find_file_schema_anchor(resource, &pointer, true, &mut budget, &mut result) {
                return None;
            }
            result?
        };
        let identity = std::ptr::from_ref(target);
        if self.remaining == 0 || self.active.contains(&identity) {
            return None;
        }
        self.remaining -= 1;
        self.active.push(identity);
        let rewritten = rewrite(self, target);
        self.active.pop();
        Some(rewritten)
    }
}

fn local_schema_pointer<'a>(resource: &'a JsonValue, pointer: &str) -> Option<&'a JsonValue> {
    let mut target = resource;
    if !pointer.is_empty() {
        for token in pointer.strip_prefix('/')?.split('/') {
            let token = token.replace("~1", "/").replace("~0", "~");
            target = match target {
                JsonValue::Object(object) => object.get(&token)?,
                JsonValue::Array(array) => array.get(token.parse::<usize>().ok()?)?,
                _ => return None,
            };
            // A pointer traversing into a distinct resource needs that
            // resource's base URI. Do not silently resolve against the parent.
            if target.get("$id").is_some() {
                return None;
            }
        }
    }
    Some(target)
}

fn find_file_schema_anchor<'a>(
    schema: &'a JsonValue,
    anchor: &str,
    root: bool,
    budget: &mut usize,
    result: &mut Option<&'a JsonValue>,
) -> bool {
    let Some(object) = schema.as_object() else { return true; };
    if !root && object.contains_key("$id") {
        return true;
    }
    let Some(remaining) = budget.checked_sub(1) else { return false; };
    *budget = remaining;
    if object.get("$anchor").and_then(JsonValue::as_str) == Some(anchor)
        && result.replace(schema).is_some()
    {
        return false;
    }
    for (keyword, value) in object {
        let valid = match keyword.as_str() {
            "$defs" | "definitions" | "properties" | "patternProperties" | "dependentSchemas" | "dependencies" =>
                value.as_object().is_none_or(|map| map.values().all(|child|
                    find_file_schema_anchor(child, anchor, false, budget, result))),
            "allOf" | "anyOf" | "oneOf" | "prefixItems" =>
                value.as_array().is_none_or(|list| list.iter().all(|child|
                    find_file_schema_anchor(child, anchor, false, budget, result))),
            "items" if value.is_array() => value.as_array().is_some_and(|list| list.iter().all(|child|
                find_file_schema_anchor(child, anchor, false, budget, result))),
            "items" | "additionalItems" | "unevaluatedItems" | "contains" | "additionalProperties" |
            "unevaluatedProperties" | "propertyNames" | "if" | "then" | "else" | "not" =>
                find_file_schema_anchor(value, anchor, false, budget, result),
            _ => true,
        };
        if !valid {
            return false;
        }
    }
    true
}

fn rewrite_input_schema_for_local_file_paths(input_schema: &mut JsonValue, file_params: &[String]) -> bool {
    let mut refs = FileSchemaRefs {
        document: input_schema,
        active: Vec::new(),
        resources: Vec::new(),
        remaining: MAX_INLINE_FILE_SCHEMA_REFS,
        unsupported: false,
    };
    let file_params = file_params
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let lowered = rewrite_file_properties(input_schema, &file_params, &mut refs);
    if refs.unsupported {
        return false;
    }
    if let Some(lowered) = lowered {
        *input_schema = lowered;
    }
    true
}

fn rewrite_file_properties<'a>(
    schema: &'a JsonValue,
    file_params: &HashSet<&str>,
    refs: &mut FileSchemaRefs<'a>,
) -> Option<JsonValue> {
    let new_resource = schema.get("$id").is_some();
    if new_resource {
        refs.resources.push(schema);
    }
    let result = rewrite_file_properties_inner(schema, file_params, refs);
    if new_resource {
        refs.resources.pop();
    }
    result
}

fn rewrite_file_properties_inner<'a>(
    schema: &'a JsonValue,
    file_params: &HashSet<&str>,
    refs: &mut FileSchemaRefs<'a>,
) -> Option<JsonValue> {
    let source = schema.as_object()?;
    let mut schema = source.clone();
    if let Some(properties) = source.get("properties").and_then(JsonValue::as_object) {
        for (name, original) in properties {
            if !file_params.contains(name.as_str()) {
                continue;
            }
            let property = &mut schema["properties"][name];
            *property = lower_file_schema(original, refs, true);
            if let Some(property) = property.as_object_mut()
                && property.get("type").is_none_or(|kind| kind != "null")
            {
                let guidance = if property.get("type").is_some_and(|kind| {
                    kind == "array"
                        || kind.as_array().is_some_and(|types| {
                            types.iter().any(|kind| kind == "array")
                                && types.iter().all(|kind| kind == "array" || kind == "null")
                        })
                }) {
                    FILE_PATHS_GUIDANCE
                } else if file_schema_mentions_array(property) {
                    "Use a relative path for a file, or an array of relative paths for a file list, as specified below. Paths are relative to the primary execution environment's working directory; absolute paths and parent-directory (`..`) components are not allowed."
                } else {
                    FILE_PATH_GUIDANCE
                };
                let description = property.entry("description").or_insert(JsonValue::Null);
                match description.as_str() {
                    Some(previous) if previous.contains(guidance) => {}
                    Some(previous) if !previous.is_empty() => {
                        *description = JsonValue::String(format!("{previous} {guidance}"));
                    }
                    _ => *description = JsonValue::String(guidance.to_string()),
                }
            }
        }
    }
    for keyword in ["if", "then", "else", "not"] {
        if let Some(original) = source.get(keyword) {
            if matches!(keyword, "if" | "not") && root_file_predicate_erases_content(original, file_params) {
                refs.unsupported = true;
            }
            if let Some(lowered) = rewrite_file_properties(original, file_params, refs) {
                schema.insert(keyword.into(), lowered);
            }
        }
    }
    for keyword in ["dependentSchemas", "dependencies"] {
        if let Some(dependencies) = source.get(keyword).and_then(JsonValue::as_object) {
            for (name, child) in dependencies {
                if let Some(lowered) = rewrite_file_properties(child, file_params, refs) {
                    schema[keyword][name] = lowered;
                }
            }
        }
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = source.get(keyword).and_then(JsonValue::as_array) {
            let mut changed = false;
            let rewritten: Vec<_> = branches.iter().map(|branch| {
                rewrite_file_properties(branch, file_params, refs).map_or_else(
                    || branch.clone(),
                    |lowered| { changed = true; lowered },
                )
            }).collect();
            if keyword == "oneOf" && changed {
                // Disjoint non-file tag values still distinguish alternatives.
                // When they share the same non-file predicate, only erased
                // file constraints can create new overlap.
                let base = without_file_properties(&branches[0], file_params);
                let same_nonfile = branches.iter().all(|branch| without_file_properties(branch, file_params) == base);
                let distinct_before = branches.iter().enumerate().all(|(i, branch)|
                    !branches[..i].iter().any(|previous| strip_schema_annotations(previous) == strip_schema_annotations(branch)));
                if same_nonfile && distinct_before {
                    schema.remove(keyword);
                    add_file_schema_constraint(&mut schema, serde_json::json!({"anyOf": rewritten}));
                    continue;
                }
                if !disjoint_schema_tags(branches, file_params) {
                    refs.unsupported = true;
                }
            }
            if changed {
                schema.insert(keyword.into(), JsonValue::Array(rewritten));
            }
        }
    }
    if let Some(reference) = source.get("$ref").and_then(JsonValue::as_str) {
        match refs.with_local_ref(reference, |refs, target| rewrite_file_properties(target, file_params, refs)) {
            Some(Some(lowered)) => {
                schema.remove("$ref");
                add_file_schema_constraint(&mut schema, lowered);
            }
            Some(None) => {}
            None => refs.unsupported = true,
        }
    }
    (schema != *source).then_some(JsonValue::Object(schema))
}

fn strip_schema_annotations(schema: &JsonValue) -> JsonValue {
    let JsonValue::Object(object) = schema else { return schema.clone(); };
    JsonValue::Object(object.iter().filter(|(key, _)|
        !matches!(key.as_str(), "title" | "description" | "examples" | "$comment" | "default")
    ).map(|(key, value)| (key.clone(), value.clone())).collect())
}

fn without_file_properties(schema: &JsonValue, file_params: &HashSet<&str>) -> JsonValue {
    let mut schema = strip_schema_annotations(schema);
    if let Some(properties) = schema.get_mut("properties").and_then(JsonValue::as_object_mut) {
        properties.retain(|name, _| !file_params.contains(name.as_str()));
    }
    schema
}

fn disjoint_schema_tags(branches: &[JsonValue], file_params: &HashSet<&str>) -> bool {
    let tag = |branch: &JsonValue, name: &str| {
        if branch.get("required")?.as_array()?.iter().any(|key| key == name) {
            branch.get("properties")?.get(name)?.get("const").cloned()
        } else {
            None
        }
    };
    branches.iter().enumerate().all(|(i, branch)| {
        branches[..i].iter().all(|other| {
            branch.get("properties").and_then(JsonValue::as_object).is_some_and(|properties| {
                properties.keys().any(|name| !file_params.contains(name.as_str())
                    && tag(branch, name).zip(tag(other, name)).is_some_and(|(a, b)| a != b))
            })
        })
    })
}

fn root_file_predicate_erases_content(schema: &JsonValue, file_params: &HashSet<&str>) -> bool {
    schema.get("$ref").is_some()
        || schema.get("properties").and_then(JsonValue::as_object).is_some_and(|props| {
            props.iter().any(|(name, value)| file_params.contains(name.as_str()) && file_predicate_erases_content(value))
        })
        || ["allOf", "anyOf", "oneOf"].iter().any(|key| schema.get(key).and_then(JsonValue::as_array)
            .is_some_and(|branches| branches.iter().any(|child| root_file_predicate_erases_content(child, file_params))))
        || ["if", "then", "else", "not"].iter().any(|key| schema.get(key)
            .is_some_and(|child| root_file_predicate_erases_content(child, file_params)))
}

fn file_predicate_erases_content(schema: &JsonValue) -> bool {
    let Some(object) = schema.as_object() else { return false; };
    object.iter().any(|(key, value)| match key.as_str() {
        "description" | "title" | "$comment" | "minItems" | "maxItems" | "minContains" | "maxContains" => false,
        "type" => !(value == "array" || value == "null" || value.as_array()
            .is_some_and(|types| types.iter().all(|kind| kind == "array" || kind == "null"))),
        "items" | "prefixItems" | "contains" | "additionalItems" | "unevaluatedItems"
        | "anyOf" | "allOf" | "oneOf" | "not" | "if" | "then" | "else" => {
            value.as_array().map_or_else(|| file_predicate_erases_content(value),
                |children| children.iter().any(file_predicate_erases_content))
        }
        _ => true,
    })
}

fn add_file_schema_constraint(schema: &mut Map<String, JsonValue>, constraint: JsonValue) {
    match constraint {
        JsonValue::Object(object)
            if schema
                .keys()
                .all(|key| matches!(key.as_str(), "description" | "title"))
                && object.keys().all(|key| !schema.contains_key(key)) =>
        {
            schema.extend(object);
        }
        constraint => {
            let all_of = schema
                .entry("allOf")
                .or_insert_with(|| JsonValue::Array(Vec::new()));
            if let Some(branches) = all_of.as_array_mut() {
                branches.push(constraint);
            }
        }
    }
}

fn lower_file_type(kind: &str) -> &str {
    match kind {
        "array" | "null" => kind,
        _ => "string",
    }
}

fn lowered_file_literal(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Null => serde_json::json!({"type": "null"}),
        JsonValue::Array(values) => {
            let mut schema = serde_json::json!({
                "type": "array",
                "minItems": values.len(),
                "maxItems": values.len(),
            });
            let shapes: Vec<_> = values.iter().map(lowered_file_literal).collect();
            if let Some((first, rest)) = shapes.split_first() {
                if rest.iter().all(|shape| shape == first) {
                    schema["items"] = first.clone();
                } else {
                    schema["prefixItems"] = JsonValue::Array(shapes);
                }
            }
            schema
        }
        _ => serde_json::json!({"type": "string"}),
    }
}

const FILE_ARRAY_ITEM_KEYWORDS: [&str; 5] = [
    "items",
    "prefixItems",
    "additionalItems",
    "contains",
    "unevaluatedItems",
];

fn file_schema_has(
    schema: &Map<String, JsonValue>,
    predicate: &impl Fn(&Map<String, JsonValue>) -> bool,
) -> bool {
    predicate(schema)
        || ["allOf", "anyOf"].iter().any(|key| {
            schema
                .get(*key)
                .and_then(JsonValue::as_array)
                .is_some_and(|branches| {
                    branches
                        .iter()
                        .filter_map(JsonValue::as_object)
                        .any(|branch| file_schema_has(branch, predicate))
                })
        })
}

fn file_schema_mentions_array(schema: &Map<String, JsonValue>) -> bool {
    file_schema_has(schema, &|schema| {
        schema.get("type").is_some_and(|kind| {
            kind == "array"
                || kind
                    .as_array()
                    .is_some_and(|types| types.iter().any(|kind| kind == "array"))
        }) || FILE_ARRAY_ITEM_KEYWORDS
            .iter()
            .any(|key| schema.contains_key(*key))
    })
}

fn lower_file_schema<'a>(
    schema: &'a JsonValue,
    refs: &mut FileSchemaRefs<'a>,
    value_position: bool,
) -> JsonValue {
    let new_resource = schema.get("$id").is_some();
    if new_resource {
        refs.resources.push(schema);
    }
    let lowered = lower_file_schema_inner(schema, refs, value_position);
    if new_resource {
        refs.resources.pop();
    }
    lowered
}

fn lower_file_schema_inner<'a>(
    schema: &'a JsonValue,
    refs: &mut FileSchemaRefs<'a>,
    value_position: bool,
) -> JsonValue {
    let Some(source) = schema.as_object() else {
        return match schema {
            JsonValue::Bool(false) => schema.clone(),
            _ if value_position => serde_json::json!({"type": "string"}),
            _ => schema.clone(),
        };
    };

    let mut lowered = Map::new();
    // Only constraints on the local value survive. Provider object constraints
    // (including object enums/consts) cannot constrain a path string directly.
    for key in [
        "description",
        "title",
        "$defs",
        "definitions",
        "minItems",
        "maxItems",
        "uniqueItems",
        "minContains",
        "maxContains",
    ] {
        if let Some(value) = source.get(key) {
            lowered.insert(key.to_string(), value.clone());
        }
    }
    if let Some(kind) = source.get("type") {
        if let Some(kind) = kind.as_str() {
            lowered.insert(
                "type".into(),
                JsonValue::String(lower_file_type(kind).into()),
            );
        } else if let Some(kinds) = kind.as_array() {
            let mut unique = Vec::new();
            for kind in kinds
                .iter()
                .filter_map(JsonValue::as_str)
                .map(lower_file_type)
            {
                if !unique.contains(&kind) {
                    unique.push(kind);
                }
            }
            if let [kind] = unique.as_slice() {
                lowered.insert("type".into(), JsonValue::String((*kind).into()));
            } else if !unique.is_empty() {
                lowered.insert("type".into(), serde_json::json!(unique));
            }
        }
    }
    for keyword in FILE_ARRAY_ITEM_KEYWORDS {
        if let Some(child) = source.get(keyword) {
            let child = if let Some(items) = child.as_array() {
                JsonValue::Array(
                    items
                        .iter()
                        .map(|item| lower_file_schema(item, refs, true))
                        .collect(),
                )
            } else {
                lower_file_schema(child, refs, true)
            };
            lowered.insert(keyword.into(), child);
        }
    }
    let explicit_array = FILE_ARRAY_ITEM_KEYWORDS
        .iter()
        .any(|key| lowered.contains_key(*key));
    if let Some(items) = lowered.get("items")
        && lowered.get("contains") == Some(items)
        && !lowered.contains_key("prefixItems")
        && !lowered.contains_key("minContains")
        && !lowered.contains_key("maxContains")
        && items.is_object()
    {
        // If every array item already matches contains, the default match
        // count is precisely a nonempty array. The provider supports minItems.
        lowered.remove("contains");
        if lowered
            .get("minItems")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            < 1
        {
            lowered.insert("minItems".into(), serde_json::json!(1));
        }
    }
    if refs
        .document
        .get("$schema")
        .and_then(JsonValue::as_str)
        .is_none_or(|dialect| dialect.contains("2020-12"))
        && lowered.get("items") == Some(&JsonValue::Bool(false))
        && let Some(prefix) = lowered.get("prefixItems").and_then(JsonValue::as_array)
    {
        let max_items = prefix.len() as u64;
        if let Some((first, rest)) = prefix.split_first()
            && rest.iter().all(|item| item == first)
        {
            // A homogeneous closed prefix can live in the provider's
            // supported items/minItems/maxItems subset without approximation.
            let item = first.clone();
            lowered.remove("prefixItems");
            lowered.insert("items".into(), item);
        }
        if lowered
            .get("maxItems")
            .and_then(JsonValue::as_u64)
            .is_none_or(|max| max > max_items)
        {
            lowered.insert("maxItems".into(), serde_json::json!(max_items));
        }
    }
    if explicit_array || source.get("type").is_some_and(|kind| kind == "array") {
        for keyword in ["not", "if", "then", "else"] {
            if let Some(child) = source.get(keyword) {
                if matches!(keyword, "not" | "if") && file_predicate_erases_content(child) {
                    refs.unsupported = true;
                }
                lowered.insert(keyword.into(), lower_file_schema(child, refs, false));
            }
        }
    }
    let alternative_position = value_position && !explicit_array && !lowered.contains_key("type");
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = source.get(keyword).and_then(JsonValue::as_array) {
            let branch_is_value = keyword != "allOf" && alternative_position;
            let mut unique = Vec::with_capacity(branches.len());
            for branch in branches {
                let lowered = lower_file_schema(branch, refs, branch_is_value);
                if !unique.contains(&lowered) {
                    unique.push(lowered);
                }
            }
            if unique.len() == 1 {
                add_file_schema_constraint(&mut lowered, unique.remove(0));
            } else if keyword == "allOf" {
                lowered.insert("allOf".into(), JsonValue::Array(unique));
            } else {
                // Provider alternatives can overlap after projection to paths.
                add_file_schema_constraint(&mut lowered, serde_json::json!({"anyOf": unique}));
            }
        }
    }
    if let Some(reference) = source.get("$ref").and_then(JsonValue::as_str) {
        match refs.with_local_ref(reference, |refs, target| lower_file_schema(target, refs, false)) {
            Some(target) => add_file_schema_constraint(&mut lowered, target),
            None => refs.unsupported = true,
        }
    }
    if let Some(values) = source.get("enum").and_then(JsonValue::as_array) {
        let mut unique = Vec::new();
        for value in values {
            let shape = lowered_file_literal(value);
            if !unique.contains(&shape) {
                unique.push(shape);
            }
        }
        let shape = if unique.len() == 1 {
            unique.remove(0)
        } else {
            serde_json::json!({"anyOf": unique})
        };
        add_file_schema_constraint(&mut lowered, shape);
    }
    if let Some(value) = source.get("const") {
        add_file_schema_constraint(&mut lowered, lowered_file_literal(value));
    }
    if value_position && !file_schema_has(&lowered, &|schema| schema.contains_key("type")) {
        let kind = if file_schema_mentions_array(&lowered) {
            "array"
        } else {
            "string"
        };
        lowered.insert("type".into(), serde_json::json!(kind));
    }
    if value_position
        && file_schema_mentions_array(&lowered)
        && !file_schema_has(&lowered, &|schema| {
            FILE_ARRAY_ITEM_KEYWORDS
                .iter()
                .any(|key| schema.contains_key(*key))
        })
    {
        lowered.insert("items".into(), serde_json::json!({"type": "string"}));
    }
    JsonValue::Object(lowered)
}

fn callable_namespace_with_prefix(namespace: &str, prefix_mcp_tool_names: bool) -> String {
    if !prefix_mcp_tool_names || namespace.starts_with(LEGACY_MCP_TOOL_NAME_PREFIX) {
        namespace.to_string()
    } else {
        format!("{LEGACY_MCP_TOOL_NAME_PREFIX}{namespace}")
    }
}

fn callable_name_hash_suffix(raw_identity: &str) -> String {
    let hash = sha1_hex(raw_identity.as_bytes());
    format!("_{}", &hash[..CALLABLE_NAME_HASH_LEN])
}

fn append_hash_suffix(value: &str, raw_identity: &str) -> String {
    format!("{value}{}", callable_name_hash_suffix(raw_identity))
}

fn append_namespace_hash_suffix(namespace: &str, raw_identity: &str) -> String {
    if let Some(namespace) = namespace.strip_suffix(MCP_TOOL_NAME_DELIMITER) {
        format!(
            "{}{}{}",
            namespace,
            callable_name_hash_suffix(raw_identity),
            MCP_TOOL_NAME_DELIMITER
        )
    } else {
        append_hash_suffix(namespace, raw_identity)
    }
}

fn truncate_name(value: &str, max_len: usize) -> String {
    value.chars().take(max_len).collect()
}

fn fit_callable_parts_with_hash(
    namespace: &str,
    tool_name: &str,
    raw_identity: &str,
    reserved_len: usize,
) -> (String, String) {
    let suffix = callable_name_hash_suffix(raw_identity);
    let max_tool_len = MAX_TOOL_NAME_LENGTH.saturating_sub(namespace.len() + reserved_len);
    if max_tool_len >= suffix.len() {
        let prefix_len = max_tool_len - suffix.len();
        return (
            namespace.to_string(),
            format!("{}{}", truncate_name(tool_name, prefix_len), suffix),
        );
    }

    let max_namespace_len = MAX_TOOL_NAME_LENGTH.saturating_sub(suffix.len() + reserved_len);
    (truncate_name(namespace, max_namespace_len), suffix)
}
