//! The agent status schema with its report recovery arguments, shared by list, wait and interrupt.

use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::TurnExecutionStopCause;
use serde_json::Value;
use serde_json::json;

pub(super) fn agent_status_output_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "string",
                "enum": [
                    AgentStatus::PendingInit, AgentStatus::Running, AgentStatus::Interrupted,
                    AgentStatus::Shutdown, AgentStatus::NotFound
                ]
            },
            {
                "type": "object",
                "properties": {
                    "completed": {
                        "type": ["string", "null"]
                    }
                },
                "required": ["completed"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "completed_with_surface": {
                        "type": "object",
                        "properties": {
                            "last_agent_message": {
                                "type": ["string", "null"]
                            },
                            "surfaced_result": {
                                "type": "object",
                                "properties": {
                                    "adapter": {"type": "string"},
                                    "value": {},
                                    "canonicalMessage": {"type": "string"}
                                },
                                "required": ["adapter", "value"],
                                "additionalProperties": false
                            }
                        },
                        "required": ["last_agent_message", "surfaced_result"],
                        "additionalProperties": false
                    }
                },
                "required": ["completed_with_surface"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "stopped": {
                        "type": "object",
                        "properties": {
                            "last_agent_message": {"type": ["string", "null"]},
                            "stop_cause": {"type": "string", "enum": [TurnExecutionStopCause::SubagentContextBudget]}
                        },
                        "required": ["last_agent_message", "stop_cause"],
                        "additionalProperties": false
                    }
                },
                "required": ["stopped"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "errored": {
                        "type": "string"
                    }
                },
                "required": ["errored"],
                "additionalProperties": false
            }
        ]
    })
}

pub(super) fn report_recovery_arguments(pointer: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "artifact_id": { "type": "string" },
            "selectors": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "kind": { "const": "json_pointer" },
                        "pointer": { "const": pointer }
                    },
                    "required": ["kind", "pointer"],
                    "additionalProperties": false
                },
                "minItems": 1,
                "maxItems": 1
            }
        },
        "required": ["artifact_id", "selectors"],
        "additionalProperties": false
    })
}

pub(super) fn agent_previous_status_output_schema(previous_status_description: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "previous_status": {
                "description": previous_status_description,
                "allOf": [agent_status_output_schema()]
            }
        },
        "required": ["previous_status"],
        "additionalProperties": false
    })
}
