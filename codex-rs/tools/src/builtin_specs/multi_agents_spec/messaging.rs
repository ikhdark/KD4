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
    "Bound workers can send just revision to use their own task and attempt. Otherwise supply both IDs. ",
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
const SEND_TARGETS: &str =
    "Explicit recipients for the same message. Supply either target or a non-empty targets list; each recipient returns queued or failed.";
const SEND_TARGET: &str =
    "Relative or canonical task name to message, as `task_name` from agent_control/spawn.";
const SEND_MESSAGE_ID: &str =
    "Optional retry identity (1..256 bytes), scoped to sender and recipient. Reuse only for the identical message. The returned acknowledgment confirms queue admission or prior acceptance, not consumption or task completion.";
const PROGRESS_TASK_ID: &str = "Nonempty task identity, at most 256 bytes.";
const PROGRESS_ATTEMPT_ID: &str =
    "Nonempty attempt identity, at most 256 bytes; use a new identity for a retry.";
const PROGRESS_REVISION: &str =
    "Monotonically increasing revision within this task and attempt. Older/equal revisions are acknowledged without redelivery.";
const SEND_TEXT: &str = "Message text to queue on the target agent.";
const FOLLOWUP_TARGET: &str = concat!(
    "Optional agent ID or task name. ",
    "Omit to use the bound thread; an explicit target must match.",
);
const FOLLOWUP_ASSIGNMENT_ID: &str =
    "Exact assignment UUID bound to the target; use the ID from agent_control/spawn or agent_task/get.";
const FOLLOWUP_ATTEMPT_ID: &str =
    "Exact active attempt UUID bound to the target; after an amendment, use the new attempt ID.";
const FOLLOWUP_TEXT: &str =
    "Instructions or evidence within the bound assignment. This message cannot replace the contract or authorize new work.";
const TASK_NAME_ALIAS: &str =
    "Alias for target, accepting task_name from agent_control/spawn directly.";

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
        // Preserve the task_name spelling returned by agent_control/spawn.
        ("task_name".to_string(), task_name_alias_schema()),
        ("message_id".into(), JsonSchema::string(Some(SEND_MESSAGE_ID.into()))),
        ("progress".into(), JsonSchema {
            description: Some(PROGRESS_SNAPSHOT.into()),
            one_of: Some([false, true].into_iter().map(|explicit| {
                let mut fields = BTreeMap::from([("revision".to_string(), JsonSchema {
                    minimum: Some(0.into()),
                    maximum: Some(9_007_199_254_740_991_u64.into()),
                    ..JsonSchema::integer(Some(PROGRESS_REVISION.into()))
                })]);
                if explicit {
                    fields.insert("task_id".into(), JsonSchema::string(Some(PROGRESS_TASK_ID.into())));
                    fields.insert("attempt_id".into(), JsonSchema::string(Some(PROGRESS_ATTEMPT_ID.into())));
                }
                let required = fields.keys().cloned().collect();
                JsonSchema::object(fields, Some(required), Some(false.into()))
            }).collect()),
            ..JsonSchema::default()
        }),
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
            JsonSchema::string(Some(FOLLOWUP_TARGET.to_string())),
        ),
        (
            "assignment_id".to_string(),
            JsonSchema::string(Some(FOLLOWUP_ASSIGNMENT_ID.into())),
        ),
        (
            "attempt_id".to_string(),
            JsonSchema::string(Some(FOLLOWUP_ATTEMPT_ID.into())),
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
            Some(vec!["assignment_id".into(), "attempt_id".into(), "message".into()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

/// Accept the spawn result's task_name in direct messages and follow-ups.
fn task_name_alias_schema() -> JsonSchema {
    JsonSchema::string(Some(TASK_NAME_ALIAS.to_string()))
}
