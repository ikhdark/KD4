//! Owns the spec of the tool that waits for agents.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use crate::builtin_specs::multi_agents_spec::AgentAcceptance;
use crate::builtin_specs::multi_agents_spec::ChildCompletionReason;
use crate::builtin_specs::multi_agents_spec::output::report_recovery_arguments;

const WAIT_FOR_WORKERS: &str = concat!(
    "Wait in this turn until your workers need you. ",
    "It returns when a worker has finished, has published something for you, waits for your answer or can no longer go on, and on new user input; it never needs a deadline. ",
    "Workers that you already have the result of do not end it while others are open.\n",
    "An outcome with delivered_as_message has its complete result in that worker's agent message, which you already have or get with your next request; do not retrieve it again. ",
    "Otherwise use outcome.receipt. If a receipt you need is not shown, call receipt_batch_recovery with its arguments when present, else result_recovery. ",
    "pending lists the workers that this call did not return; it does not interrupt them.",
);
const WAIT_FOR_ROOT: &str = concat!(
    "Wait for a message, for example the root's answer to what you published. ",
    "It also returns when your prerequisites change or when the root's turn has ended and nobody can answer. Needs no deadline.",
);
const WAIT_TARGETS: &str =
    "Task names or thread IDs. Omit to wait for all your open and queued workers.";
const WAIT_COMPLETION_MODE: &str =
    "ready (default) returns with the first that finished; all only once every one has, or one needs you.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    /// Earlier threads also say `any`.
    #[default]
    #[serde(alias = "any")]
    Ready,
    All,
}

impl CompletionMode {
    const ALL: [Self; 2] = [Self::Ready, Self::All];
}

pub fn wait_agent_tool(worker: bool) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: if worker { WAIT_FOR_ROOT } else { WAIT_FOR_WORKERS }.to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_parameters(worker),
        output_schema: Some(if worker { worker_output_schema() } else { root_output_schema() }.into()),
    })
}

fn wait_parameters(worker: bool) -> JsonSchema {
    let properties = if worker {
        BTreeMap::new()
    } else {
        BTreeMap::from([
            (
                "targets".to_string(),
                JsonSchema::array(JsonSchema::string(None), Some(WAIT_TARGETS.into())),
            ),
            (
                "completion_mode".to_string(),
                JsonSchema::string_enum(
                    CompletionMode::ALL.map(|mode| json!(mode)).into(),
                    Some(WAIT_COMPLETION_MODE.into()),
                ),
            ),
        ])
    };
    JsonSchema::object(properties, None, Some(false.into()))
}

fn worker_output_schema() -> Value {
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
    json!({
        "type": "object",
        "properties": {
            "message": {"type": "string"},
            "timed_out": {"type": "boolean"},
            "dependency_readiness": {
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
            }
        },
        "required": ["message", "timed_out"],
        "additionalProperties": false
    })
}

fn root_output_schema() -> Value {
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
                                "returned_before": {"const": true},
                                "unavailable": {"type": "string"},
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
                    "not_started": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {"task_name": {"type": "string"}, "reason": {"type": "string"}},
                            "required": ["task_name", "reason"],
                            "additionalProperties": false
                        }
                    },
                    "pending": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {"task_name": {"type": "string"}, "thread_id": {"type": "string"}},
                            "required": ["task_name"],
                            "additionalProperties": false
                        }
                    },
                    "acceptance": {"const": AgentAcceptance::NotEvaluated}
                },
                "required": ["reason", "outcomes", "pending", "acceptance"],
                "additionalProperties": false
            },
            "blocked": {"type": "array", "items": {"type": "object", "additionalProperties": true}}
        },
        "required": ["message", "timed_out"],
        "additionalProperties": false
    })
}
