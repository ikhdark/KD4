//! Owns the JSON limits on values a client submits.

use codex_app_server_protocol_types as types;
use serde_json::Map;
use serde_json::Value;

use super::wrap_property;

// Constraints on submitted values must not narrow provider output or history.
pub(super) fn constrain_submission(name: &str, object: &mut Map<String, Value>) {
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
