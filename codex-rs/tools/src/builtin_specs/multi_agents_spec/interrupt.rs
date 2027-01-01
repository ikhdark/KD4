//! Owns the spec of the tool that interrupts an agent.

use std::collections::BTreeMap;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use super::output::agent_previous_status_output_schema;

const INTERRUPT_TARGET: &str =
    "Task name or thread ID of the agent.";
const INTERRUPT_AGENT: &str = concat!(
    "Pause an agent: its current turn ends and it keeps its task. followup_task continues it. ",
    "To stop it for good call agent_control/abandon instead; that alone is enough.",
);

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
        output_schema: Some(agent_previous_status_output_schema().into()),
    })
}
