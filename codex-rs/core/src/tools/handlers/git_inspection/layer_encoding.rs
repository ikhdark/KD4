//! Owns how file bytes of a staged layer view are encoded.

use codex_git_utils::PatchEncoding;
use serde::Deserialize;
use serde_json::json;

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LayerEncoding {
    #[default]
    Utf8OrHex,
    Hex,
}

const PATH_LAYERS: [&str; 3] = ["committed", "index", "worktree"];

pub(super) fn encode_layer_payloads(value: &mut serde_json::Value, encoding: LayerEncoding) {
    for layer in PATH_LAYERS {
        if let Some(content) = value[layer].as_object_mut() {
            encode_layer_body(content, encoding);
        }
    }
}

fn encode_layer_body(
    content: &mut serde_json::Map<String, serde_json::Value>,
    encoding: LayerEncoding,
) {
    let utf8 = if matches!(encoding, LayerEncoding::Utf8OrHex) {
        content.get("data_hex")
            .and_then(serde_json::Value::as_str)
            .and_then(|data| hex::decode(data).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
    } else {
        None
    };
    if let Some(text) = utf8 {
        content.remove("data_hex");
        content.insert("data_encoding".into(), json!(PatchEncoding::Utf8));
        content.insert("data_utf8".into(), json!(text));
    } else {
        content.insert("data_encoding".into(), json!(PatchEncoding::Hex));
    }
}

/// Move exact duplicate bodies to an observation-local table. Each layer
/// keeps its own mode/OID, byte count and raw SHA-256.
pub(super) fn compact_layer_payloads(value: &mut serde_json::Value, encoding: LayerEncoding) {
    let mut bodies: Vec<serde_json::Value> = Vec::new();
    for layer in PATH_LAYERS {
        let Some(content) = value[layer].as_object_mut() else {
            continue;
        };
        let mut payload = serde_json::Map::new();
        if let Some(hex) = content.remove("data_hex") {
            payload.insert("data_hex".into(), hex);
        }
        let payload = serde_json::Value::Object(payload);
        let index = bodies.iter().position(|body| body == &payload).unwrap_or_else(|| {
            let index = bodies.len();
            bodies.push(payload);
            index
        });
        content.insert("content_index".into(), json!(index));
    }
    for body in &mut bodies {
        if let Some(payload) = body.as_object_mut() {
            encode_layer_body(payload, encoding);
        }
    }
    value["layer_contents"] = serde_json::Value::Array(bodies);
}
