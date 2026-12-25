//! Owns the spec of the tool that lists agents.

use std::collections::BTreeMap;

use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use crate::builtin_specs::multi_agents_spec::CompletedAgentStatus;
use crate::builtin_specs::multi_agents_spec::output::agent_status_output_schema;
use crate::builtin_specs::multi_agents_spec::output::report_recovery_arguments;
use serde_json::Value;

const LIST_AGENTS: &str = concat!(
    "List live agents of this root, including /root and possibly yourself. ",
    "status_only:true with since_revision is enough for polling; finished reports are delivered automatically. ",
    "Recover an omitted report with its completed_report_recovery arguments through read_tool_output instead of waking the worker. ",
    "When interrupting, pass only the agents you mean to agent_control/interrupt, never every row. ",
    "A completed status proves neither task completion nor fresh sources.",
);
const LIST_STATUS_ONLY: &str = concat!(
    "Omit task previews and the bodies of completed reports; ",
    "completed_report_recovery recovers them. Default false.",
);
const LIST_SINCE_REVISION: &str = concat!(
    "Revision from an earlier list with the same path_prefix, compact and status_only. ",
    "unchanged:true comes with empty arrays: keep the earlier list. Otherwise the new list replaces it.",
);

pub fn create_list_agents_tool() -> ToolSpec {
    let mut properties = BTreeMap::from([(
        "path_prefix".to_string(),
        JsonSchema::string(Some(
            "Task-path prefix filter; trailing slashes are ignored. Omit to list all live agents."
                .to_string(),
        )),
    )]);
    properties.insert("compact".into(), JsonSchema::boolean(Some(
        "Omit repeated task-message previews; terminal reports exceeding the aggregate budget have exact recovery. Default false.".into(),
    )));
    properties.insert("status_only".into(), JsonSchema::boolean(Some(
        LIST_STATUS_ONLY.into(),
    )));
    properties.insert("since_revision".into(), JsonSchema::string(Some(
        LIST_SINCE_REVISION.into(),
    )));

    ToolSpec::Function(ResponsesApiTool {
        name: "list_agents".to_string(),
        description: LIST_AGENTS.to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: Some(list_agents_output_schema().into()),
    })
}

pub(in crate::builtin_specs::multi_agents_spec) fn list_agents_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agents": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "agent_name": {
                            "type": "string",
                            "description": "Canonical task name for the agent when available, otherwise the agent id."
                        },
                        "agent_status": {
                            "description": "Last known lifecycle status, not task acceptance. Status-only mode and the inline report budget can replace completed bodies with distinct status strings; use completed_report_recovery for exact full recovery.",
                            "oneOf": [
                                agent_status_output_schema(),
                                { "type": "string", "enum": [
                                    CompletedAgentStatus::Completed, CompletedAgentStatus::CompletedWithSurface
                                ] }
                            ]
                        },
                        "last_task_message": {
                            "type": ["string", "null"],
                            "description": "Most recent user or inter-agent instruction received by the agent, when available; null in compact or status_only views."
                        },
                        "runtime_loaded": {
                            "type": "boolean",
                            "description": "Whether the agent's thread is currently loaded in this process."
                        }
                    },
                    "required": ["agent_name", "agent_status", "last_task_message", "runtime_loaded"],
                    "additionalProperties": false
                },
                "description": "Live agents visible in the current root thread tree."
            },
            "typed_tasks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": true
                },
                "description": "Durable typed-task status including workspace identity, progress, lease, pending gates, stale reason, and next action."
            },
            "unresolved_descendants": {
                "type": "array",
                "items": { "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2 }
            },
            "report_retrieval": {
                "type": "array",
                "items": { "type": "object", "additionalProperties": true },
                "description": "Host-recorded child handoff kind and full-report acquisition (not_recorded, partial, complete or unknown), independent of completed lifecycle status. Complete means the full canonical bytes or root JSON value reached a native caller; it does not prove model-visible delivery, semantic review or integration. Recovery uses immutable parent-owned artifacts."
            },
            "revision": { "type": "string", "description": "Opaque visible-view identity, independent of omitted content; not a source or acceptance revision." },
            "unchanged": { "type": "boolean", "description": "If true retain the prior visible snapshot; empty arrays do not revoke existing failures or agents. Hidden report recovery may still change." },
            "task_text_recovery": { "type": ["string", "null"] },
            "completed_report_recovery": {
                "type": "object",
                "description": "Exact immutable terminal statuses omitted by this call, including final messages, surfaced values, and any over-budget failure or stop details. Its canonical_sha256 identifies omitted content independently of the visible revision and can change on unchanged:true. Invoke tool through its advertised namespace with these arguments and follow any continuation; the artifact is caller-thread scoped and survives later report changes or agent deletion.",
                "properties": {
                    "tool": { "type": "string", "enum": ["read_tool_output"] },
                    "arguments": report_recovery_arguments("/agents"),
                    "canonical_sha256": { "type": "string" },
                    "canonical_bytes": { "type": "integer" }
                },
                "required": ["tool", "arguments", "canonical_sha256", "canonical_bytes"],
                "additionalProperties": false
            }
        },
        "required": ["agents", "typed_tasks"],
        "additionalProperties": false
    })
}
