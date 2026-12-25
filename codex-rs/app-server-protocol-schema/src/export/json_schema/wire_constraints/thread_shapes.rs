//! Owns the JSON rules for thread, turn or page replies.

use codex_app_server_protocol_types as types;
use serde_json::Map;
use serde_json::Value;

use super::wrap_property;

pub(super) fn constrain_thread_contract(name: &str, object: &mut Map<String, Value>) {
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
