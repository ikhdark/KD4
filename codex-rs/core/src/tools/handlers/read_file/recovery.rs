//! Owns the recovery instructions a read packet carries.

use codex_tool_artifacts::source::snapshot::file_recovery_recipe;
use serde_json::json;

use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS;
use crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES;

use super::packet::ReadPacket;

const FIXTURE_RECOVERY: &str =
    "The fixture is immutable. Call read_file on the same fixture path with smaller lines or bytes selectors covering the missing ranges.";

pub(super) fn attach_recovery_recipe(output: &mut serde_json::Value, artifact_id: &str, script_consumer: bool) {
    if let Some(mut recovery) = file_recovery_recipe(output, artifact_id, READ_TOOL_OUTPUT_MAX_SELECTORS)
    {
        // Preserve the consumer's existing byte budget across this
        // mechanical continuation. Otherwise a script-sized read
        // silently falls back to 16 KiB recovery pages. The recovery
        // owner still enforces its serialized cap and exact scope.
        if script_consumer && let Some(arguments) = recovery["arguments"].as_object_mut() {
            arguments.insert("max_bytes".into(), json!(READ_TOOL_OUTPUT_SCRIPT_MAX_BYTES));
        }
        output["recovery"] = recovery;
    }
}

/// Drops instructions no snapshot backs and states what the rest completes.
pub(super) fn settle_recovery(packet: &mut ReadPacket, from_fixture: bool) {
    let ReadPacket { output, projected, retained, .. } = packet;
    if retained.artifact_id.is_none() {
        for packet in [&mut *output, &mut *projected] {
            if from_fixture && packet["complete"] != true {
                packet["delivery_note"] = json!(FIXTURE_RECOVERY);
            }
            if let Some(fields) = packet.as_object_mut() {
                for field in ["continuation", "recovery", "page_selectors"] { fields.remove(field); }
            }
            for selected in packet["results"].as_array_mut().into_iter().flatten() {
                if let Some(fields) = selected.as_object_mut() {
                    for field in ["continuation", "child_selectors", "subdivision_plan"] { fields.remove(field); }
                }
            }
        }
    }
    for packet in [output, projected] {
        let complete = packet["complete"] == true;
        let file_complete = packet["file_complete"] == true;
        if let Some(recovery) = packet.get_mut("recovery") {
            recovery["selection_complete"] = json!(complete);
            recovery["file_complete"] = json!(file_complete);
        }
    }
}
