//! Owns which tools a worker sees advertised.

use codex_protocol::protocol::SessionSource;

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;

pub(super) fn restrict_worker_tool_exposure(
    turn_context: &TurnContext,
    runtimes: &mut [RegisteredTool],
    patch_exposed: bool,
) {
    if !matches!(turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }
    // Narrow advertisement only. Keep the registered runtime so stale direct
    // calls still reach assignment authorization, including terminal blockers.
    for tool in runtimes {
        let available = tool.authorization_class().available_to_subagents()
            && !matches!(tool.tool_name().name.as_str(), "spawn_agent" | "followup_task" | "set_agent_gate")
            && (tool.authorization_class() != TypedToolClass::StructuredEdit
                || tool.tool_name().name == "apply_patch");
        if !available {
            tool.set_exposure(ToolExposure::Hidden);
        } else if !patch_exposed && tool.tool_name().name == "apply_patch" {
            // A worker that authorization always refuses for apply_patch does not
            // advertise it; the runtime stays registered for the typed refusal.
            tool.set_exposure(ToolExposure::Hidden);
        }
    }
}
