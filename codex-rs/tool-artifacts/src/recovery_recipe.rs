//! Owns the call that tells the model how to read a retained artifact back.

use serde::Serialize;
use serde_json::Value;
use serde_json::json;

/// The tool that reads a retained artifact.
pub const READ_TOOL_OUTPUT_TOOL_NAME: &str = "read_tool_output";

/// Readers compare this shape field by field, and the model sees its key order.
/// A caller that needs another key adds it to the returned value.
pub fn recovery_recipe(artifact_id: impl Serialize, selectors: impl Serialize) -> Value {
    json!({"tool": READ_TOOL_OUTPUT_TOOL_NAME, "arguments": {
        "artifact_id": artifact_id, "selectors": selectors,
    }})
}

/// Reads the artifact from its first byte up to `end`.
pub fn byte_recovery_recipe(artifact_id: impl Serialize, end: impl Serialize) -> Value {
    recovery_recipe(artifact_id, [json!({"kind": "bytes", "start": 0, "end": end})])
}

/// Reads the text an artifact keeps at one JSON pointer.
pub fn pointer_recovery_recipe(artifact_id: impl Serialize, pointer: &str) -> Value {
    recovery_recipe(artifact_id, [json!({"kind": "json_pointer", "pointer": pointer})])
}

/// Reads the end of a command log, where a command reports its result.
pub fn command_log_recovery_recipe(artifact_id: impl Serialize) -> Value {
    recovery_recipe(artifact_id, [json!({"kind": "tail", "lines": 200, "max_bytes": 4096})])
}
