use super::string_literal;
use codex_app_server_protocol_types as types;
use serde_json::Map;
use serde_json::Value;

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
                "properties": {"status": {"not": {"const": types::ThreadCommandOutputReadStatus::Available}}}
            }));
            object.insert("then".into(), json!({
                "properties": {
                    "dataBase64": {"type": "null"}, "nextCursor": {"type": "null"},
                    "captureComplete": {"type": "null"}
                }
            }));
            object.insert("else".into(), json!({
                "required": ["dataBase64", "captureComplete"],
                "properties": {"dataBase64": {"type": "string"}, "captureComplete": {"type": "boolean"}}
            }));
        }
        "Turn" => {
            object.insert("allOf".into(), json!([
                {
                    "if": { "required": ["status"], "properties": {
                        "status": { "not": { "const": types::TurnStatus::Failed } }
                    } },
                    "then": { "properties": { "error": { "type": "null" } } }
                },
                {
                    "if": { "required": ["itemsView"], "properties": {
                        "itemsView": { "const": types::TurnItemsView::NotLoaded }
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
        "FsCopyParams" | "FsCreateDirectoryParams" | "FsGetMetadataParams"
        | "FsReadDirectoryParams" | "FsReadFileParams" | "FsReadFileRangeParams"
        | "FsRemoveParams" | "FsWatchParams" | "FsWriteFileParams" => {
            for field in ["sourcePath", "destinationPath", "path"] {
                wrap_property(object, field, json!({"anyOf": [
                    {"pattern": ABSOLUTE}, {"pattern": "^[Ff][Ii][Ll][Ee]:"}
                ]}));
            }
            return;
        }
        "PluginInstallParams" | "PluginReadParams" | "PluginShareSaveParams"
        | "ProcessSpawnParams" => {
            for field in ["marketplacePath", "pluginPath", "path", "cwd"] {
                wrap_property(object, field, json!({"pattern": ABSOLUTE}));
            }
            return;
        }
        "PluginInstalledParams" | "PluginListParams" => {
            for field in ["cwds"] {
                wrap_property(object, field, json!({"items": {"pattern": ABSOLUTE}}));
            }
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

// Constraints on submitted values must not narrow provider output or history.
fn constrain_submission(name: &str, object: &mut Map<String, Value>) {
    use serde_json::json;
    if let Some(fields) = crate::export::legacy_permission_fields(name) {
        for (field, value) in fields {
            object["properties"][field] = json!({"enum": [value, null]});
        }
    }
    if matches!(name, "ThreadStartParams" | "ThreadSettingsUpdateParams" | "TurnStartParams") {
        object["properties"]["disabledPluginIds"] = json!({"type": ["null", "array"], "maxItems": 0});
    }
    if matches!(name, "TurnStartParams" | "ThreadSettingsUpdateParams") {
        object["properties"]["collaborationMode"] = json!({
            "type": ["null", "object"], "required": ["mode", "settings"],
            "properties": {
                "mode": {"const": types::ModeKind::Default},
                "settings": {"type": "object", "properties": {
                    "model": {"type": ["string","null"]},
                    "reasoning_effort": object["properties"]["effort"].clone()
                }}
            }
        });
    }
    if name == "ThreadMetadataUpdateParams" {
        object["properties"]["daybreakEnabled"] = json!({"type":"null"});
    }
    if name == "McpResourceReadParams" {
        for key in ["originCallId", "target", "connectorId"] {
            object["properties"][key] = json!({"type":"null"});
        }
    }
    if matches!(name, "TurnStartParams" | "TurnSteerParams" | "ThreadQueueAddParams"
        | "ThreadQueueUpdateParams" | "ThreadQueueReplaceParams")
    {
        wrap_property(object, "input", json!({"items": {
            "if": {"properties": {"type": {"const": "image"}}},
            "then": {"properties": {"url": {"pattern": "^[Dd][Aa][Tt][Aa]:"}}}
        }}));
    }
    if matches!(name, "TurnStartParams" | "TurnSteerParams" | "ThreadQueueAddParams") {
        // Draft-07 counts characters; the server also checks UTF-8 and aggregate byte limits.
        wrap_property(object, "additionalContext", json!({
            "maxProperties": 64, "propertyNames": {"maxLength": 256}
        }));
    }
    if matches!(name, "TurnStartParams" | "TurnSteerParams") {
        object["properties"]["toolOutput"] = json!({"type": "null"});
    }
    match name {
        "TurnSteerParams" => {
            // Null and omission both select direct steering. A queued transfer needs both guards.
            object.insert("anyOf".into(), json!([
                {"properties": {"queuedSubmissionId": {"type": "null"}, "expectedRevision": {"type": "null"}}},
                {"required": ["queuedSubmissionId", "expectedRevision"], "properties": {
                    "queuedSubmissionId": {"type": "string", "minLength": 1},
                    "expectedRevision": {"type": "integer"}
                }}
            ]));
        }
        "ThreadRollbackParams" => wrap_property(object, "expectedTurnId", json!({"minLength": 1})),
        "ThreadStartParams" | "ThreadForkParams" => {
            object["properties"]["ephemeral"] = json!({"enum": [false, null]});
        }
        "ThreadResumeParams" => wrap_property(object, "history", json!({
            "items": {"not": {"properties": {"type": {"const": "other"}}}}
        })),
        "ThreadInjectItemsParams" => {
            let images = json!({"items": {
                "if": {"properties": {"type": {"const": "input_image"}}},
                "then": {"properties": {"image_url": {"pattern": "^[Dd][Aa][Tt][Aa]:"}}}
            }});
            wrap_property(object, "items", json!({"items": {
                "allOf": [
                    {"if": {"properties": {"type": {"const": "message"}}},
                     "then": {"properties": {"content": &images}}},
                    {"if": {"properties": {"type": {"enum": ["function_call_output", "custom_tool_call_output"]}}},
                     "then": {"properties": {"output": &images}}}
                ],
                "not": {"properties": {"type": {"enum": ["other", "compaction_trigger"]}}},
                "if": {"properties": {"type": {"enum": ["message", "additional_tools"]}}},
                "then": {"properties": {"role": {"not": {"pattern":
                    "^(?:[Ss][Yy][Ss][Tt][Ee][Mm]|[Dd][Ee][Vv][Ee][Ll][Oo][Pp][Ee][Rr])$"}}}}
            }}));
        }
        "ClientOutputObservation" => {
            for field in ["observationId", "clientClockId", "threadId", "turnId",
                "outputId", "revision", "displayedThreadId", "uiId"]
            {
                wrap_property(object, field, json!({"pattern": r"\S", "maxLength": 256}));
            }
            object.insert("if".into(), json!({"required": ["paintedAtNs"],
                "properties": {"paintedAtNs": {"type": "integer"}}}));
            object.insert("then".into(), json!({"required": ["displayedThreadId"],
                "properties": {"displayedThreadId": {"type": "string"}}}));
        }
        "CommandExecParams" => wrap_property(object, "processId", json!({"maxLength": 8192})),
        "ThreadSettingsUpdateParams" => {
            wrap_property(object, "updateId", json!({"pattern": r"\S", "maxLength": 128}));
            let mut settings = vec![json!({"required": ["serviceTier"]})];
            for key in ["cwd", "approvalPolicy", "permissions", "model", "effort", "summary", "personality"] {
                settings.push(json!({"required": [key], "properties": {(key): {"not":{"type":"null"}}}}));
            }
            settings.push(json!({"required":["collaborationMode"],"properties":{"collaborationMode":{
                "type":"object","properties":{"settings":{"anyOf":[
                    {"required":["model"],"properties":{"model":{"type":"string"}}},
                    {"required":["reasoning_effort"],"properties":{"reasoning_effort":{"type":"string"}}}
                ]}}
            }}}));
            object.insert("if".into(), json!({"required":["updateId"],"properties":{"updateId":{"type":"string"}}}));
            object.insert("then".into(), json!({"anyOf": settings}));
        }
        _ => {}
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
