//! Shows the result of a plan update when the script printed nothing.

use std::collections::BTreeMap;

use codex_tools::ToolName;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;

use crate::tools::code_mode::packet::CodeModePacketReceipt;

/// Shows the update as `text(result)` would. A part of it would say less than its recovery
/// directory, which repeats the whole plan.
pub(super) fn show_plan_updates(
    packet: &CodeModePacketReceipt,
    nested_presentations: &mut BTreeMap<usize, (String, bool)>,
) {
    for result in &packet.nested_results {
        if result.failed || !result.output_truncated || result.tool_name != UPDATE_PLAN_TOOL_NAME {
            continue;
        }
        let Some(printed) = packet.nested_recovery.get(&result.ordinal)
            .and_then(|entry| entry.pointer("/outcome/result"))
            .and_then(|raw| codex_code_mode::model_visible_tool_result(
                &ToolName::plain(UPDATE_PLAN_TOOL_NAME), raw,
            )) else { continue };
        nested_presentations.insert(result.ordinal, (printed.to_string(), false));
    }
}
