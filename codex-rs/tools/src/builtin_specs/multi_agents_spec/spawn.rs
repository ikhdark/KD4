//! Owns the spec of the tool that starts an agent.

use std::collections::BTreeMap;

use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use super::assignment::typed_assignment_schema;
use serde_json::Value;

const SPAWN_AGENT_COMMON: &str = concat!(
    r#"Root only. Starts a worker in the shared checkout; follow the delegation policy. task_name "task_3" creates `/root/task_3`, and either name addresses it. "#,
    "A registered task name wins over a compact UUID; use a hyphenated UUID for a concrete thread. ",
    "Check worker eligibility in the latest <tool_search_sources> before assigning tool-dependent work. ",
    "The typed assignment is the worker's only input: no conversation is inherited, so put every fact and user restriction it needs in the assignment. ",
    "Model and reasoning effort are inherited, and the root's current service tier always applies; name no role, model, effort or tier.\n",
    "Edits need a nonempty write_scope; the host records every change in it. ",
    "Never infer write authority from natural-language instructions. ",
    "Read-only work has write_scope [] and a nonempty read_scope, and must stay free of writes, including indirect ones. ",
    "Write each criterion as an observable result and ask for raw evidence and exact inputs. ",
    "Reported results do not replace verification at the affected consumer.\n",
    "A worker that has to wait for its dependencies or for a free slot is queued, and the host starts it. ",
    "So spawn dependent work together with what it depends on, and do not count slots. ",
    "Do not spawn a queued worker again: wait can target it, interrupt withdraws it, and a message reports it if it cannot start. It is dropped if this turn ends first.\n",
    r#"Complete accepted call: {"operation":"spawn","arguments":{"task_name":"fix_parser","assignment":{"objective":"<outcome>","write_scope":[{"path":"src/parser.rs"}],"acceptance_criteria":[{"id":"fix","text":"<observable result>"}]}}}"#,
);
const SPAWN_AGENT_BATCH: &str = concat!(
    "\nFor several workers pass arguments.assignments, an array of these argument objects without the operation wrapper. ",
    "Results come in input order as spawned or queued with result, or failed with tool_failure. ",
    "A refusal does not undo its siblings: never replay the batch or relaunch a success, and reconcile an uncertain attempt before a retry.\n",
);
const SPAWN_AGENT_SINGLE: &str = concat!(
    "\nMatching spawn hooks require one direct call per assignment. ",
    "For several workers, use the single-assignment form above in separate calls with no assignments array. ",
    "Reconcile each outcome and do not relaunch a success.\n",
);
const SPAWN_AGENT_HANDOFF: &str = concat!(
    "The host delivers each worker's terminal outcome to you; one that did not complete may carry only the receipt's summary, blockers and next_action. ",
    "Take a completion up in your next substantive step, not in a round of its own. ",
    "Overlap warnings may also reach the worker. They are advisory, not dependencies or proof of redundancy or completion.",
);
const SPAWN_TASK_NAME: &str =
    "Task name for the new agent. Use lowercase letters, digits, and underscores; `root` is reserved.";
const SPAWN_ASSIGNMENTS: &str =
    "Independent ready spawns, each with its own task_name and assignment. Use distinct task names.";
const SPAWN_RACE: &str =
    "True when the assignments are rival answers to one question: the first worker to complete stops the others. Rivals that edit files need a cwd each.";
const SPAWN_CWD: &str =
    "Optional absolute local repository directory for this child. Use it when the parent is projectless or targets another already-authorized repository. Assignment scopes then lie in that repository. Omit to inherit the parent's cwd. This does not add workspace roots or broaden inherited permissions.";

#[derive(Debug, Clone, Copy, Default)]
pub struct SpawnAgentToolOptions {
    pub single_assignment_only: bool,
}

pub fn create_spawn_agent_tool_v2(options: SpawnAgentToolOptions) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "spawn_agent".to_string(),
        description: spawn_agent_tool_description_v2(options.single_assignment_only),
        strict: false,
        defer_loading: None,
        parameters: spawn_agent_input_schema_v2(options.single_assignment_only),
        output_schema: Some(spawn_agent_output_schema_v2().into()),
    })
}

fn spawn_agent_input_schema_v2(single_assignment_only: bool) -> JsonSchema {
    let mut properties = spawn_agent_common_properties_v2();
    properties.insert(
        "task_name".to_string(),
        JsonSchema {
            pattern: Some(r"^(?!root$)[a-z0-9_]+$(?![\s\S])".to_string()),
            min_length: Some(1),
            ..JsonSchema::string(Some(SPAWN_TASK_NAME.to_string()))
        },
    );

    let single = JsonSchema::object(
        properties,
        Some(vec!["task_name".into(), "assignment".into()]),
        Some(false.into()),
    );
    if single_assignment_only {
        return single;
    }
    let batch = JsonSchema::object(
        BTreeMap::from([("race".into(), JsonSchema::switch(crate::SwitchNeed::Action, Some(SPAWN_RACE.into()))), (
            "assignments".into(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(
                    JsonSchema {
                        schema_ref: Some("#/oneOf/0".into()),
                        ..JsonSchema::default()
                    },
                    Some(SPAWN_ASSIGNMENTS.into()),
                )
            },
        )]),
        Some(vec!["assignments".into()]),
        Some(false.into()),
    );

    JsonSchema {
        one_of: Some(vec![single, batch]),
        ..JsonSchema::object(BTreeMap::new(), None, None)
    }
}

fn spawn_agent_common_properties_v2() -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        ("assignment".into(), typed_assignment_schema()),
        (
            "cwd".into(),
            JsonSchema::string(Some(SPAWN_CWD.into())),
        ),
    ])
}

// Keep tool/assignment mechanics here; audit policy belongs to the base instructions,
// and assignment guidance belongs to protocol/src/agent_execution_guidance.rs.
fn spawn_agent_tool_description_v2(single_assignment_only: bool) -> String {
    let form = if single_assignment_only {
        SPAWN_AGENT_SINGLE
    } else {
        SPAWN_AGENT_BATCH
    };
    format!("{SPAWN_AGENT_COMMON}{form}{SPAWN_AGENT_HANDOFF}")
}

pub(in crate::builtin_specs::multi_agents_spec) fn spawn_agent_output_schema_v2() -> Value {
    let integration_plan = json!({
        "type": "string",
        "enum": ["single_writer", "root_owned"]
    });
    let write_scope = json!({
        "type": "object",
        "properties": {"path": {"type": "string"}, "recursive": {"type": "boolean"}},
        "required": ["path", "recursive"],
        "additionalProperties": false
    });
    let dependency = json!({
        "type": "object",
        "properties": {"write_scope": write_scope, "read_scope": write_scope},
        "required": ["write_scope", "read_scope"],
        "additionalProperties": false
    });
    let spawned = json!({
        "type": "object",
        "properties": {
            "task_name": {"type": "string"},
            "assignment_id": {"type": "string"},
            "attempt_id": {"type": "string"},
            "integration_plan": integration_plan,
            "coverage_id": {"type": "string"},
            "overlap_warnings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "assignment_id": {"type": "string"},
                        "attempt_id": {"type": "string"},
                        "task_name": {"type": ["string", "null"]},
                        "agent_path": {"type": ["string", "null"]},
                        "thread_id": {"type": ["string", "null"]},
                        "kind": {"enum": ["write_scope_conflict", "read_write_dependency"]},
                        "objective_matches": {"type": "boolean"},
                        "deliverable_overlap": {"type": "boolean"},
                        "existing_write_scope": write_scope,
                        "requested_write_scope": write_scope,
                        "existing_write_requested_read": dependency,
                        "requested_write_existing_read": dependency,
                        "next_action": {"type": "string"}
                    },
                    "required": ["assignment_id", "attempt_id", "task_name", "agent_path", "thread_id", "kind", "objective_matches", "deliverable_overlap", "next_action"],
                    "oneOf": [
                        {"properties": {"kind": {"const": "write_scope_conflict"}}, "required": ["existing_write_scope", "requested_write_scope"]},
                        {"properties": {"kind": {"const": "read_write_dependency"}}, "anyOf": [{"required": ["existing_write_requested_read"]}, {"required": ["requested_write_existing_read"]}]}
                    ],
                    "additionalProperties": false
                }
            }
        },
        "required": ["task_name", "assignment_id", "attempt_id", "integration_plan", "overlap_warnings"],
        "additionalProperties": false
    });
    let queued = json!({
        "type": "object",
        "properties": {
            "status": {"const": "queued"},
            "result": {
                "type": "object",
                "properties": {
                    "task_name": {"type": "string"},
                    "waiting_for": {"type": "array", "items": {"type": "string"}},
                    "coverage_id": {"type": "string"}
                },
                "required": ["task_name", "waiting_for", "coverage_id"],
                "additionalProperties": false
            }
        },
        "required": ["status", "result"],
        "additionalProperties": false
    });
    json!({
        "type": "object",
        "oneOf": [
            spawned,
            {
                "type": "object",
                "properties": {
                    "results": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "oneOf": [
                                {
                                    "type": "object",
                                    "properties": {
                                        "status": {"const": "spawned"},
                                        "result": {"$ref": "#/oneOf/0"}
                                    },
                                    "required": ["status", "result"],
                                    "additionalProperties": false
                                },
                                {"$ref": "#/oneOf/2"},
                                {
                                    "type": "object",
                                    "properties": {
                                        "status": {"const": "failed"},
                                        "tool_failure": {"type": "object"}
                                    },
                                    "required": ["status", "tool_failure"],
                                    "additionalProperties": false
                                }
                            ]
                        }
                    },
                    "tool_failure": {"type": "object"}
                },
                "required": ["results"],
                "additionalProperties": false
            },
            queued
        ]
    })
}
