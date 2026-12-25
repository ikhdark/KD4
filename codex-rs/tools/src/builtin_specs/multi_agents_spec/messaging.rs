//! Owns the specs of the tools that send text to an existing agent.

use std::collections::BTreeMap;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;

const SEND_MESSAGE: &str = concat!(
    "Queue a message for a child or peer, or one message for several targets, without starting a turn. ",
    "A batch returns accepted_targets and failed_targets; never resend to an accepted one. ",
    "Workers cannot message ancestors: with a typed task use agent_task/publish for nonterminal evidence and the receipt for blockers, otherwise the final response. ",
    "No routine progress and no requests for acknowledgment.",
);
const PROGRESS_SNAPSHOT: &str = concat!(
    "Marks a replaceable progress snapshot: a newer revision replaces one that is still queued. ",
    "Never for results, errors, blockers, control messages or meaningful transitions. ",
    "It does not authorize progress reports or messages to ancestors.",
);
const FOLLOWUP_TASK: &str = concat!(
    "Root only: send an authorized correction or urgent instruction within the assignment to a worker's exact active attempt, and start a turn if it is idle. ",
    "After a review gate recorded changes_requested, use agent_control/amend first and pass the new attempt_id. ",
    "It cannot open a new assignment; use agent_control/spawn. ",
    "Use send_message when no new turn is needed. ",
    "A returned coverage_id is an entry in your plan inventory that delivery does not settle.",
);

pub fn create_send_message_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "targets".to_string(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(
                    JsonSchema::string(None),
                    Some("Explicit recipients for the same message. Supply either target or a non-empty targets list; each recipient returns queued or failed.".to_string()),
                )
            },
        ),
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Relative or canonical task name to message, as `task_name` from agent_control/spawn."
                    .to_string(),
            )),
        ),
        // Preserve the task_name spelling returned by agent_control/spawn.
        ("task_name".to_string(), task_name_alias_schema()),
        ("message_id".into(), JsonSchema::string(Some("Optional retry identity (1..256 bytes), scoped to sender and recipient. Reuse only for the identical message. The returned acknowledgment confirms queue admission or prior acceptance, not consumption or task completion.".into()))),
        ("progress".into(), JsonSchema { description: Some(PROGRESS_SNAPSHOT.into()), ..JsonSchema::object(BTreeMap::from([
            ("task_id".into(), JsonSchema::string(Some("Nonempty task identity, at most 256 bytes.".into()))),
            ("attempt_id".into(), JsonSchema::string(Some("Nonempty attempt identity, at most 256 bytes; use a new identity for a retry.".into()))),
            ("revision".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(9_007_199_254_740_991_u64.into()), ..JsonSchema::integer(Some("Monotonically increasing revision within this task and attempt. Older/equal revisions are acknowledged without redelivery.".into())) }),
        ]), Some(vec!["task_id".into(), "attempt_id".into(), "revision".into()]), Some(false.into())) }),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Message text to queue on the target agent.".to_string(),
            ))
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
                JsonSchema {
                    // Agreeing aliases remain valid together. Equality is checked at runtime.
                    any_of: Some(["target", "task_name"].into_iter().map(|field| JsonSchema {
                        required: Some(vec![field.to_string()]),
                        ..JsonSchema::object(BTreeMap::new(), None, None)
                    }).collect()),
                    ..JsonSchema::default()
                },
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
            JsonSchema::string(Some(
                "Agent id, or canonical task name as `task_name` from agent_control/spawn, to send a follow-up task to."
                    .to_string(),
            )),
        ),
        (
            "assignment_id".to_string(),
            JsonSchema::string(Some(
                "Exact assignment UUID bound to the target; use the ID from agent_control/spawn or agent_task/get.".into(),
            )),
        ),
        (
            "attempt_id".to_string(),
            JsonSchema::string(Some(
                "Exact active attempt UUID bound to the target; after an amendment, use the new attempt ID.".into(),
            )),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Instructions or evidence within the bound assignment. This message cannot replace the contract or authorize new work.".into(),
            ))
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
            Some(vec!["target".into(), "assignment_id".into(), "attempt_id".into(), "message".into()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

/// Accept the spawn result's task_name in direct messages and follow-ups.
fn task_name_alias_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "Alias for target, accepting task_name from agent_control/spawn directly.".to_string(),
    ))
}
