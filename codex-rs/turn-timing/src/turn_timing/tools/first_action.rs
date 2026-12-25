//! Decides which tool action counts as the turn's first useful one.

use crate::turn_timing::TurnTimingState;

impl TurnTimingState {
    pub fn record_tool_gate_admitted(&self, tool_name: &str) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) {
            state
                .milestones
                .first_tool_gate_admitted_ns
                .get_or_insert(elapsed_ns);
            if tool_counts_as_useful_first_action(tool_name) {
                state
                    .milestones
                    .first_useful_tool_gate_admitted_ns
                    .get_or_insert(elapsed_ns);
            }
        }
    }

    pub fn record_tool_handler_entry(&self, tool_name: &str) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) {
            state
                .milestones
                .first_tool_handler_entry_ns
                .get_or_insert(elapsed_ns);
            match tool_action_class(tool_name) {
                ToolActionClass::Infrastructure => {
                    state
                        .milestones
                        .first_infrastructure_action_ns
                        .get_or_insert(elapsed_ns);
                }
                ToolActionClass::Discovery => {
                    state
                        .milestones
                        .first_tool_discovery_action_ns
                        .get_or_insert(elapsed_ns);
                }
                ToolActionClass::Domain => {
                    state
                        .milestones
                        .first_domain_action_ns
                        .get_or_insert(elapsed_ns);
                    state
                        .milestones
                        .first_useful_action_ns
                        .get_or_insert(elapsed_ns);
                }
            }
        }
    }

    pub fn record_tool_completion(&self, tool_name: &str, successful: bool) {
        if !successful || !tool_counts_as_useful_first_action(tool_name) {
            return;
        }
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.milestones.first_successful_useful_action_ns.is_none()
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
        {
            state.milestones.first_successful_useful_action_ns = Some(elapsed_ns);
            state.milestones.first_successful_domain_action_ns = Some(elapsed_ns);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::turn_timing) enum ToolActionClass {
    Infrastructure,
    Discovery,
    Domain,
}

pub(in crate::turn_timing) fn tool_action_class(tool_name: &str) -> ToolActionClass {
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
