//! Owns the specs of the tools that send text to an existing agent.

use std::collections::BTreeMap;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;

const SEND_MESSAGE: &str = concat!(
    "Queue a message for a child or peer, or one message for several targets, without starting a turn. ",
    "The result confirms queueing, not consumption. ",
    "Workers cannot message ancestors: with a typed task use agent_task/publish for nonterminal evidence and the receipt for blockers, otherwise the final response. ",
    "No routine progress and no requests for acknowledgment.",
);
const FOLLOWUP_TASK: &str = concat!(
    "Root only: send a worker an instruction within its assignment and start a turn if it is idle. ",
    "To a worker that has finished, this asks for a correction; a write assignment may have one. ",
    "For new work use agent_control/spawn, and send_message when no new turn is needed.",
);
const SEND_TARGETS: &str =
    "Explicit recipients for the same message. Supply either target or a non-empty targets list; each recipient returns queued or failed.";
const SEND_TARGET: &str =
    "Relative or canonical task name to message, as `task_name` from agent_control/spawn.";
const SEND_TEXT: &str = "Message text to queue on the target agent.";
const FOLLOWUP_TARGET: &str = "The worker's task name or thread ID.";
const FOLLOWUP_TEXT: &str =
    "What to change or do, with its evidence. It cannot replace the assignment or authorize new work.";

pub fn create_send_message_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "targets".to_string(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(
                    JsonSchema::string(None),
                    Some(SEND_TARGETS.to_string()),
                )
            },
        ),
        (
            "target".to_string(),
            JsonSchema::string(Some(SEND_TARGET.to_string())),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(SEND_TEXT.to_string()))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "send_message".to_string(),
        description: SEND_MESSAGE.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![
                JsonSchema::object(BTreeMap::new(), Some(vec!["target".to_string()]), None),
                JsonSchema::object(BTreeMap::new(), Some(vec!["targets".to_string()]), None),
            ]),
            ..JsonSchema::object(properties, Some(vec!["message".to_string()]), Some(false.into()))
        },
        output_schema: None,
    })
}

pub fn create_followup_task_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(FOLLOWUP_TARGET.to_string())),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(FOLLOWUP_TEXT.into()))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "followup_task".to_string(),
        description: FOLLOWUP_TASK.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["target".into(), "message".into()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}
