//! Owns which tools a worker sees advertised.

use codex_protocol::protocol::SessionSource;

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;

const WORKER_ELIGIBILITY: &str =
    "Worker eligibility in this catalog (nested tools, subject to assignment and inherited permissions):";
const WRITABLE_ONLY: &str = "Only with scoped write authority:";
const ROOT_EXTERNAL: &str =
    "Workers cannot use external tools (including web, MCP and extensions), even when the root can.";

enum WorkerEligibility {
    Eligible,
    ScopedWrite,
    Unavailable,
}

fn eligibility(tool: &RegisteredTool) -> WorkerEligibility {
    let class = tool.authorization_class();
    let name = tool.tool_name().name.as_str();
    if !class.available_to_subagents()
        || matches!(name, "spawn_agent" | "followup_task" | "set_agent_gate")
        || (class == TypedToolClass::StructuredEdit && name != "apply_patch")
    {
        WorkerEligibility::Unavailable
    } else if name == "apply_patch" {
        WorkerEligibility::ScopedWrite
    } else {
        WorkerEligibility::Eligible
    }
}

/// Report the same eligibility used for worker advertisement before the root
/// assigns work. The final manifest excludes hidden and displaced identities.
pub(super) fn worker_eligibility_notice(tools: &[&RegisteredTool]) -> Option<String> {
    if !tools.iter().any(|tool| {
        tool.authorization_class() == TypedToolClass::RootTaskControl
            && tool.runtime().operation_routes().values().any(|route| route.name == "spawn_agent")
    }) {
        return None;
    }
    let mut eligible = Vec::new();
    let mut scoped = Vec::new();
    for tool in tools {
        if !matches!(tool.exposure(), ToolExposure::Direct | ToolExposure::Deferred) {
            continue;
        }
        match eligibility(tool) {
            WorkerEligibility::Eligible => eligible.push(tool.tool_name().to_string()),
            WorkerEligibility::ScopedWrite => scoped.push(tool.tool_name().to_string()),
            WorkerEligibility::Unavailable => {}
        }
    }
    let mut notice = format!("{WORKER_ELIGIBILITY} {}.", eligible.join(", "));
    if !scoped.is_empty() {
        notice.push_str(&format!(" {WRITABLE_ONLY} {}.", scoped.join(", ")));
    }
    if !TypedToolClass::DynamicExternal.available_to_subagents() {
        notice.push(' ');
        notice.push_str(ROOT_EXTERNAL);
    }
    Some(notice)
}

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
        let available = match eligibility(tool) {
            WorkerEligibility::Eligible => true,
            WorkerEligibility::ScopedWrite => patch_exposed,
            WorkerEligibility::Unavailable => false,
        };
        if !available {
            tool.set_exposure(ToolExposure::Hidden);
        }
    }
}
