//! The dispatcher from a type name to its rules, plus the small per-type rules in it.

mod absolute_paths;
pub(super) mod error_info;
mod submissions;
mod thread_shapes;
mod timing;

use super::string_literal;
use codex_app_server_protocol_types as types;
use serde_json::Map;
use serde_json::Value;
use absolute_paths::constrain_path_contract;
use submissions::constrain_submission;
use thread_shapes::constrain_thread_contract;
use timing::constrain_timing_contract;

fn wrap_property(object: &mut Map<String, Value>, field: &str, assertion: Value) {
    if let Some(property) = object.get_mut("properties").and_then(|props| props.get_mut(field)) {
        *property = serde_json::json!({ "allOf": [property.take(), assertion] });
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
pub(super) fn constrain_app_server_object(name: &str, schema: &mut Value) {
    constrain_timing_contract(name, schema);
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    constrain_thread_contract(name, object);
    constrain_path_contract(name, object);
    constrain_submission(name, object);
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
                "properties": { "stage": { "not": { "const": types::ExperimentalFeatureStage::Beta } } }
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
        "HookRunSummary" | "HookCompletedRunSummary" | "HookMetadata" => {
            let fields = &["sourcePath"];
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
                "properties": { "access": { "const": types::FileSystemAccessMode::Deny } }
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
