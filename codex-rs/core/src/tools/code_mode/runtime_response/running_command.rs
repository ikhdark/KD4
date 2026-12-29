//! Owns the receipt shown for a running command the script did not print.

use std::collections::BTreeMap;

use codex_tools::ToolName;

use crate::tools::code_mode::command_state::command_owns_work;
use crate::tools::code_mode::nested_results::script_visible_nested_result;
use crate::tools::code_mode::packet::CodeModePacketReceipt;

/// Shows the command as `text(result)` would. The whole result is then on
/// display, so it needs no entry in the recovery directory.
pub(super) fn present_running_commands(
    packet: &mut CodeModePacketReceipt,
    nested_presentations: &mut BTreeMap<usize, (String, bool)>,
) {
    for result in &packet.nested_results {
        if result.failed || !codex_code_mode::is_command_name(&result.tool_name) {
            continue;
        }
        let Some(raw) = packet.nested_recovery.get(&result.ordinal)
            .and_then(|entry| entry.pointer("/outcome/result")) else { continue };
        if !command_owns_work(raw) || raw["output_reduced"] == true {
            continue;
        }
        let value = script_visible_nested_result(raw.clone(), &result.call_id, result.ordinal);
        let Some(printed) = codex_code_mode::printed_tool_result(&ToolName::plain(&result.tool_name), &value)
        else { continue };
        nested_presentations.insert(result.ordinal, (printed.to_string(), false));
        packet.nested_recovery.remove(&result.ordinal);
    }
}
