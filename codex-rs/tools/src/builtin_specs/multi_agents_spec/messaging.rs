//! Owns the specs of the tools that send text to an existing agent.

use std::collections::BTreeMap;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;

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
        ("progress".into(), JsonSchema { description: Some("Opt-in replaceable progress snapshot only. Never set on results, errors, blockers, control messages or meaningful transitions. Coalesces queued snapshots by sender/recipient/task/attempt and increasing revision, without crossing ordinary-message barriers. Does not authorize progress reporting or ancestor messages.".into()), ..JsonSchema::object(BTreeMap::from([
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
        description: "Queue a message for a child or peer, or the same message for explicit targets, without starting a new turn. Batches return success, partial_success or failed with accepted_targets, failed_targets and per-recipient acknowledgments/failures; partial outcomes remain data, not permission to resend accepted recipients. Sub-agents cannot message ancestors: use agent_task/publish for nonterminal evidence or dependencies when assigned a typed task; otherwise report blockers in the terminal handoff (in the receipt for typed work). Do not send routine progress or request acknowledgment. The root can use followup_task for in-scope corrections or urgent instructions on an active typed attempt."
            .to_string(),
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
        description: "Root only: send an authorized in-scope correction or urgent instruction to an existing non-root agent's exact active typed attempt; trigger a turn if idle. If running, deliver promptly at message boundaries while sampling, or after the pending tool call completes. An accepted follow-up can include coverage_id for the parent plan inventory; acceptance does not settle it. Use send_message for information that does not require a new turn. For the single correction to an initial sealed scoped write after review changes_requested, recover agent_task/get and use agent_control/amend, then pass the assignment_id and exact new attempt_id; this preserves the original receipt and write boundaries. Use agent_control/spawn for a new authorized assignment; followup_task cannot open a new assignment."
            .to_string(),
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
