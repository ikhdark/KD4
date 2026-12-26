//! Owns the spec of the tool that interrupts an agent.

use std::collections::BTreeMap;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use super::output::agent_previous_status_output_schema;

const INTERRUPT_TARGET: &str =
    "Agent id or canonical task name to interrupt (from agent_control/spawn).";
const INTERRUPT_AGENT: &str = concat!(
    "Interrupt a spawned agent's current turn, if any, and return its previous status. ",
    "Neither /root nor the caller itself is a valid target. ",
    "Pass only the intended targets, never every row from agent_team/list. ",
    "The agent remains available for messages and follow-up tasks.",
);
const INTERRUPT_PREVIOUS_STATUS: &str =
    "The agent status observed before the interrupt request was handled.";

pub fn create_interrupt_agent_tool_v2() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(INTERRUPT_TARGET.to_string())),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "interrupt_agent".to_string(),
        description: INTERRUPT_AGENT.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: Some(agent_previous_status_output_schema(INTERRUPT_PREVIOUS_STATUS).into()),
    })
}
