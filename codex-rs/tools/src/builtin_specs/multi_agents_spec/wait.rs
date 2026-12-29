//! Owns the spec of the tool that waits for agents.

use std::collections::BTreeMap;

use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use crate::builtin_specs::multi_agents_spec::AgentAcceptance;
use crate::builtin_specs::multi_agents_spec::ChildCompletionReason;
use crate::builtin_specs::multi_agents_spec::output::report_recovery_arguments;
use serde_json::Value;

const WAIT_AGENT: &str = concat!(
    "Wait in this turn. Without targets it returns on worker progress or new input, or at once when the owned assignments have settled. ",
    "Process new input first; its content arrives with your next request. ",
    "Empty typed_deltas alone is no reason to wait again. ",
    "If an earlier wait result was lost, follow previous_delivery.recovery unchanged.\n",
    "With targets (task names or thread IDs of your descendants) it returns when any (default), ready or all of them have finished: durable terminal outcomes, not acceptance. ",
    "An outcome with delivered_as_message has its complete result in that worker's agent message, which you already have or get with your next request; do not retrieve it again. ",
    "Otherwise use the sealed receipt in outcome.receipt; it leaves out handoff_source_manifest and host_layouts, source evidence that only the host uses. ",
    "Recover required omitted receipts with read_tool_output using receipt_batch_recovery.arguments when present; match /receipts entries by both assignment_id and attempt_id. ",
    "If receipt_available is true but you have a required receipt by none of these ways, call agent_task with outcome.result_recovery.arguments unchanged (operation get); inspect the returned receipt for that attempt. ",
    "To continue with already bound attempts, pass completion.continuation unchanged as continuation. ",
    "If setup ended before binding attempts, completion.unresolved_targets contains the original targets; to continue, pass them as targets with completion.mode as completion_mode. ",
    "pending means not returned by this call, not necessarily still running.\n",
    "New input, cancellation or a deadline returns the partial result and does not interrupt workers. ",
    "A root wait without targets can interrupt an expired worker after the host recovers its exact stalled attempt. ",
    "A store failure after binding selected attempts retains observed outcomes and unresolved attempts in details.partial_completion.",
);
const WAIT_DEPENDENCIES: &str = concat!(
    "Report whether this worker's declared prerequisites are ready, not child completion. ",
    "The first call returns ready and blockers. ",
    "A wait without targets also reports a change to them.",
);
const WAIT_IMMEDIATE_SNAPSHOT: &str =
    "Use agent_team/list or agent_task/get for an immediate status snapshot.";
const WAIT_TIMEOUT_CORRECTION: &str =
    "Use a value in the advertised range or omit timeout_ms for event-driven waiting.";
const WAIT_DEPENDENCY_CURSOR: &str =
    "With dependencies_only, the last typed_deltas[0].dependency_readiness.cursor: wait for a change from it. Omit for an immediate observation.";
const WAIT_TARGETS: &str =
    "Start a new selection of descendant task names or thread IDs, pinning their current attempts. Duplicates are coalesced. To add or intentionally select new attempts, use targets, not a continuation.";
const WAIT_CONTINUATION: &str =
    "Pass completion.continuation unchanged to wait for the remaining exact attempts in the same mode. Only timeout_ms may be set for the resumed wait.";
const WAIT_COMPLETION_MODE: &str =
    "Requires targets. Default any returns one terminal producer; ready returns terminal producers found in the first productive scan; all waits for every selected producer.";
const WAIT_MAILBOX_ONLY: &str =
    "Default false. True waits only for mailbox, deferred-result or new user input; no task-state scan or maintenance nudge.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    #[default]
    Any,
    Ready,
    All,
}

impl CompletionMode {
    pub(super) const ALL: [Self; 3] = [Self::Any, Self::Ready, Self::All];
}

const MIN_WAIT_TIMEOUT_MS: i64 = 60_000;
const MAX_WAIT_TIMEOUT_MS: i64 = 60 * 60 * 1000;
/// How often a wait looks for stalled agents. It does not end the wait.
pub const WAIT_MAINTENANCE_INTERVAL_MS: u64 = 60_000;

pub fn wait_agent_tool(worker: bool) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: WAIT_AGENT.to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_agent_tool_parameters_v2(worker),
        output_schema: Some(wait_output_schema_v2(worker).into()),
    })
}

/// Reject an invalid explicit deadline before subscribing or publishing a wait.
/// Omission alone selects the existing event-driven wait without a deadline.
pub fn validate_wait_timeout_ms(
    timeout_ms: Option<i64>,
) -> Result<Option<i64>, crate::FunctionCallError> {
    if let Some(ms) = timeout_ms
        && !(MIN_WAIT_TIMEOUT_MS..=MAX_WAIT_TIMEOUT_MS).contains(&ms)
    {
        let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
            codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
            format!(
                "agent_team/wait: timeout_ms must be an integer from {MIN_WAIT_TIMEOUT_MS} through {MAX_WAIT_TIMEOUT_MS}; no wait was started",
            ),
        );
        failure.field_errors.push(codex_protocol::tool_failure::ToolFieldError {
            path: "/timeout_ms".into(),
            expected: format!("integer in {MIN_WAIT_TIMEOUT_MS}..={MAX_WAIT_TIMEOUT_MS}"),
            correction: format!("{WAIT_TIMEOUT_CORRECTION} {WAIT_IMMEDIATE_SNAPSHOT}"),
        });
        return Err(crate::FunctionCallError::structured(failure));
    }
    Ok(timeout_ms)
}

fn wait_timeout_description() -> String {
    format!(
        "Explicit caller deadline in milliseconds, from {MIN_WAIT_TIMEOUT_MS} through {MAX_WAIT_TIMEOUT_MS}; out-of-range values are rejected before waiting. \
         {WAIT_IMMEDIATE_SNAPSHOT} \
         Omit to keep waiting; the default {WAIT_MAINTENANCE_INTERVAL_MS} ms interval is internal maintenance cadence only and does not return an unchanged result.",
    )
}

fn wait_agent_tool_parameters_v2(worker: bool) -> JsonSchema {
    let mut properties = BTreeMap::from([
        (
            "targets".to_string(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(JsonSchema::string(None), Some(WAIT_TARGETS.into()))
            },
        ),
        (
            "continuation".into(),
            continuation_schema(Some(WAIT_CONTINUATION)),
        ),
        (
            "completion_mode".to_string(),
            JsonSchema::string_enum(CompletionMode::ALL.map(|mode| json!(mode)).into(), Some(WAIT_COMPLETION_MODE.into())),
        ),
        (
            "mailbox_only".to_string(),
            JsonSchema::boolean(Some(WAIT_MAILBOX_ONLY.to_string())),
        ),
        (
            "timeout_ms".to_string(),
            JsonSchema {
                minimum: Some(MIN_WAIT_TIMEOUT_MS.into()),
                maximum: Some(MAX_WAIT_TIMEOUT_MS.into()),
                ..JsonSchema::integer(Some(wait_timeout_description()))
            },
        ),
    ]);
    if worker {
        properties.extend([
            (
                "dependencies_only".to_string(),
                JsonSchema::boolean(Some(WAIT_DEPENDENCIES.into())),
            ),
            (
                "dependency_cursor".to_string(),
                JsonSchema::string(Some(WAIT_DEPENDENCY_CURSOR.into())),
            ),
        ]);
    }

    // The outer object owns field types and descriptions. Closed branches constrain
    // just the combinations, including explicit false flags accepted by WaitArgs.
    let flag = |value| JsonSchema {
        enum_values: Some(vec![json!(value)]),
        ..JsonSchema::boolean(None)
    };
    let mode = |required: Option<&str>, fields: &[(&str, JsonSchema)]| {
        let mut fields = fields
            .iter()
            .map(|(field, schema)| ((*field).into(), schema.clone()))
            .collect::<BTreeMap<_, _>>();
        fields.insert("timeout_ms".into(), JsonSchema::default());
        if worker && required != Some("dependencies_only") {
            fields.insert("dependencies_only".into(), flag(false));
        }
        JsonSchema::object(fields, required.map(|field| vec![field.into()]), Some(false.into()))
    };
    let mut modes = vec![
        // Progress and mailbox-only waits have the same accepted field shape.
        mode(None, &[("mailbox_only", JsonSchema::default())]),
        mode(Some("targets"), &[
            ("targets", JsonSchema::default()),
            ("completion_mode", JsonSchema::default()),
            ("mailbox_only", flag(false)),
        ]),
        mode(Some("continuation"), &[
            ("continuation", JsonSchema::default()),
            ("mailbox_only", flag(false)),
        ]),
    ];
    if worker {
        modes.push(mode(Some("dependencies_only"), &[
            ("dependencies_only", flag(true)),
            ("dependency_cursor", JsonSchema::default()),
            ("mailbox_only", flag(false)),
        ]));
    }
    JsonSchema {
        one_of: Some(modes),
        ..JsonSchema::object(properties, None, Some(false.into()))
    }
}

fn continuation_schema(description: Option<&str>) -> JsonSchema {
    let pending_attempt = JsonSchema::object(
        BTreeMap::from([
            ("assignment_id".into(), JsonSchema::string(None)),
            ("attempt_id".into(), JsonSchema::string(None)),
            ("thread_id".into(), JsonSchema::string(None)),
        ]),
        Some(vec!["assignment_id".into(), "attempt_id".into(), "thread_id".into()]),
        Some(false.into()),
    );
    JsonSchema {
        description: description.map(str::to_owned),
        ..JsonSchema::object(
            BTreeMap::from([
                ("mode".into(), JsonSchema::string_enum(CompletionMode::ALL.map(|mode| json!(mode)).into(), None)),
                ("pending".into(), JsonSchema {
                    min_items: Some(1),
                    ..JsonSchema::array(pending_attempt, None)
                }),
            ]),
            Some(vec!["mode".into(), "pending".into()]),
            Some(false.into()),
        )
    }
}

fn wait_output_schema_v2(worker: bool) -> Value {
    let progress = json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "assignment_id": {"type": "string"},
                "thread_id": {"type": "string"}
            },
            "anyOf": [
                {"type": "object", "required": ["assignment_id"]},
                {"type": "object", "required": ["thread_id"]}
            ],
            "additionalProperties": true
        }
    });
    let typed_deltas = if worker {
        let blocker = json!({
            "type": "object",
            "properties": {
                "assignment_id": {"type": "string"},
                "state": {"enum": ["unknown", "self_reference", "cyclic", "incomplete", "blocked", "failed", "violated", "abandoned"]},
                "detail": {"type": "string"}
            },
            "required": ["assignment_id", "state", "detail"],
            "additionalProperties": false
        });
        let readiness = json!({
            "type": "object",
            "properties": {
                "assignment_id": {"type": "string"},
                "attempt_id": {"type": "string"},
                "revision": {"type": "integer"},
                "cursor": {"type": "string"},
                "ready": {"type": "boolean"},
                "blockers": {"type": "array", "items": blocker}
            },
            "required": ["assignment_id", "attempt_id", "revision", "cursor", "ready", "blockers"],
            "additionalProperties": false
        });
        json!({"oneOf": [progress, {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"dependency_readiness": readiness},
                "required": ["dependency_readiness"],
                "additionalProperties": false
            },
            "minItems": 1,
            "maxItems": 1
        }]})
    } else {
        progress
    };
    json!({
        "type": "object",
        "properties": {
            "message": {"type": "string"},
            "timed_out": {"type": "boolean"},
            "completion": {
                "type": "object",
                "properties": {
                    "reason": {"enum": [
                        ChildCompletionReason::Completed,
                        ChildCompletionReason::Cancelled,
                        ChildCompletionReason::TimedOut
                    ]},
                    "mode": {"enum": CompletionMode::ALL},
                    "outcomes": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "assignment_id": {"type": "string"},
                                "attempt_id": {"type": "string"},
                                "receipt": {
                                    "type": "object",
                                    "additionalProperties": true
                                },
                                "receipt_available": {"type": "boolean"},
                                "delivered_as_message": {"const": true},
                                "receipt_batch_recovery": {
                                    "type": "object",
                                    "properties": {
                                        "tool": {"const": "read_tool_output"},
                                        "arguments": report_recovery_arguments("/receipts"),
                                        "receipt_count": {"type": "integer", "minimum": 2},
                                        "canonical_sha256": {"type": "string"},
                                        "canonical_bytes": {"type": "integer"}
                                    },
                                    "required": ["tool", "arguments", "receipt_count", "canonical_sha256", "canonical_bytes"],
                                    "additionalProperties": false
                                },
                                "result_recovery": {
                                    "type": "object",
                                    "properties": {
                                        "tool": {"const": "agent_task"},
                                        "arguments": {
                                            "type": "object",
                                            "properties": {
                                                "operation": {"const": "get"},
                                                "arguments": {
                                                    "type": "object",
                                                    "properties": {
                                                        "assignment_id": {"type": "string"},
                                                        "attempt_id": {"type": "string"}
                                                    },
                                                    "required": ["assignment_id", "attempt_id"],
                                                    "additionalProperties": false
                                                }
                                            },
                                            "required": ["operation", "arguments"],
                                            "additionalProperties": false
                                        }
                                    },
                                    "required": ["tool", "arguments"],
                                    "additionalProperties": false
                                }
                            },
                            "required": ["assignment_id", "attempt_id", "result_recovery"],
                            "additionalProperties": true
                        }
                    },
                    "pending": {"type": "array", "items": {"type": "object", "additionalProperties": true}},
                    "unresolved_targets": {"type": "array", "items": {"type": "string"}},
                    "continuation": continuation_schema(None),
                    "acceptance": {"const": AgentAcceptance::NotEvaluated}
                },
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"unresolved_targets": {"type": "null"}},
                        "required": ["pending"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "reason": {"enum": [ChildCompletionReason::Cancelled, ChildCompletionReason::TimedOut]},
                            "outcomes": {"type": "array", "maxItems": 0},
                            "pending": {"type": "null"},
                            "continuation": {"type": "null"}
                        },
                        "required": ["unresolved_targets"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "reason": {"enum": [ChildCompletionReason::Cancelled, ChildCompletionReason::TimedOut]},
                            "outcomes": {"type": "array", "maxItems": 0},
                            "pending": {"type": "null"},
                            "unresolved_targets": {"type": "null"}
                        },
                        "required": ["continuation"]
                    }
                ],
                "required": ["reason", "mode", "outcomes", "acceptance"],
                "additionalProperties": false
            },
            "typed_deltas": typed_deltas,
            "truncated_count": {"type": "integer"},
            "nudged_assignment_ids": {"type": "array", "items": {"type": "string"}},
            "previous_delivery": {
                "type": "object",
                "properties": {
                    "artifact_id": {"type": "string"},
                    "thread_id": {"type": "string"},
                    "recovery": {
                        "type": "object",
                        "properties": {
                            "tool": {"const": "read_tool_output"},
                            "arguments": {
                                "type": "object",
                                "properties": {
                                    "artifact_id": {"type": "string"},
                                    "selectors": {
                                        "type": "array",
                                        "const": [{"kind": "json_pointer", "pointer": ""}]
                                    }
                                },
                                "required": ["artifact_id", "selectors"],
                                "additionalProperties": false
                            }
                        },
                        "required": ["tool", "arguments"],
                        "additionalProperties": false
                    }
                },
                "required": ["artifact_id", "thread_id", "recovery"]
            }
        },
        "required": ["message", "timed_out", "typed_deltas", "truncated_count", "nudged_assignment_ids"],
        "additionalProperties": false
    })
}
