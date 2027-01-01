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
    "Do not poll: finished reports are delivered automatically. For a repeated status check pass since_revision. ",
    "Completed reports are not in the list: recover one with the completed_report_recovery arguments through read_tool_output instead of waking the worker. ",
    "Long failure texts are shortened; the same recovery has them in full. ",
    "Task rows leave out null and empty fields, except that a null bound_thread_id says that no worker is bound. Rows with a receipt and nothing open also leave out progress, lease and nudge fields. ",
    "A completed status proves neither task completion nor fresh sources.",
);
const LIST_SINCE_REVISION: &str = concat!(
    "Revision from an earlier list with the same path_prefix. ",
    "On unchanged:true keep the earlier list despite empty arrays, but check completed_report_recovery: omitted reports may change independently. ",
    "Otherwise the new list replaces it.",
);
const LIST_PATH_PREFIX: &str =
    "Task-path prefix filter; trailing slashes are ignored. Omit to list all live agents.";

pub fn create_list_agents_tool() -> ToolSpec {
    let mut properties = BTreeMap::from([(
        "path_prefix".to_string(),
        JsonSchema::string(Some(LIST_PATH_PREFIX.to_string())),
    )]);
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
                        "agent_name": { "type": "string" },
                        "agent_status": {
                            "oneOf": [
                                agent_status_output_schema(),
                                { "type": "string", "enum": [
                                    CompletedAgentStatus::Completed, CompletedAgentStatus::CompletedWithSurface
                                ] }
                            ]
                        },
                        "last_task_message": { "type": "null" },
                        "runtime_loaded": { "type": "boolean" }
                    },
                    "required": ["agent_name", "agent_status", "runtime_loaded"],
                    "additionalProperties": false
                }
            },
            "typed_tasks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": true
                }
            },
            "unresolved_descendants": {
                "type": "array",
                "items": { "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2 }
            },
            "queued_workers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "task_name": { "type": "string" },
                        "waiting_for": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["task_name", "waiting_for"],
                    "additionalProperties": false
                }
            },
            "revision": { "type": "string" },
            "unchanged": { "type": "boolean" },
            "task_text_recovery": { "type": ["string", "null"] },
            "completed_report_recovery": {
                "type": "object",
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
