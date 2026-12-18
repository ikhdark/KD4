//! Turn-level tool timing. `closure` pairs accepted executions with delivery and
//! persistence, `dispatch` records lifecycle snapshots from `tool_dispatch_trace`,
//! and `output` buffers projection costs for generation and snapshot boundaries.

pub(super) mod closure;
pub(super) mod dispatch;
pub(super) mod output;

pub(super) const MAX_TOOL_CALL_TIMINGS: usize = 1_024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolActionClass {
    Infrastructure,
    Discovery,
    Domain,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolCallTimingLineage<'a> {
    pub parent_call_id: Option<&'a str>,
    pub parent_cell_id: Option<&'a str>,
    pub runtime_tool_call_id: Option<&'a str>,
}

pub(super) fn tool_action_class(tool_name: &str) -> ToolActionClass {
    // Only known built-in namespaces carry our registration semantics. An
    // external MCP tool with a coincidentally identical suffix is domain work.
    let builtin = !tool_name.contains('.')
        || ["functions.", "collaboration.", "agents."].iter().any(|prefix| tool_name.starts_with(prefix));
    if !builtin {
        return ToolActionClass::Domain;
    }
    let tool_name = tool_name.rsplit('.').next().unwrap_or(tool_name);
    if matches!(
        tool_name,
        "exec"
            | "update_plan"
            | "request_user_input"
            | "request_permissions"
            | "wait"
            | "wait_agent"
            | "spawn_agent"
            | "send_message"
            | "send_input"
            | "followup_task"
            | "list_agents"
            | "interrupt_agent"
            | "close_agent"
            | "resume_agent"
            | "wait_for_environment"
            | "write_stdin"
    ) {
        ToolActionClass::Infrastructure
    } else if matches!(
        tool_name,
        "tool_search" | "list_mcp_resources"
    ) {
        ToolActionClass::Discovery
    } else {
        ToolActionClass::Domain
    }
}

/// Compatibility predicate for the legacy useful-action fields. Useful now
/// means domain work: neither control plumbing nor tool-schema discovery.
pub fn tool_counts_as_useful_first_action(tool_name: &str) -> bool {
    tool_action_class(tool_name) == ToolActionClass::Domain
}
