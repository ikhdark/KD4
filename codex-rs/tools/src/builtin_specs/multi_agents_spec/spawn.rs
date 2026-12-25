//! Owns the spec of the tool that starts an agent.

use std::collections::BTreeMap;

use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use super::assignment::typed_assignment_schema;
use serde_json::Value;

const SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION: &str =
    "Optional worker service tier: omit for Standard on read-only workers or to inherit the root's live tier on writable workers when supported. `default` selects Standard; `priority` selects Fast. Set only when requested; an explicit override remains local to this worker.";

const SPAWN_AGENT: &str = concat!(
    r#"Root only. Starts a worker in the shared checkout; follow the delegation policy. task_name "task_3" creates `/root/task_3`, and either name addresses it. "#,
    "A registered task name wins over a compact UUID; use a hyphenated UUID for a concrete thread. ",
    "The typed assignment is the worker's only input: no conversation is inherited, so put every fact and user restriction it needs in the assignment. ",
    "Model and reasoning effort are inherited; name no role, model or effort.\n",
    "An assignment that edits files needs a nonempty write_scope and a source_inspection criterion for a file in it. ",
    "Never infer write authority from natural-language instructions. ",
    "Read-only work has write_scope [] and a nonempty read_scope, and must stay free of writes, including indirect ones. ",
    "Use report_only criteria for findings and for permitted builds, benchmarks and other checks, and ask for raw evidence and exact inputs.\n",
    r#"Complete accepted call: {"operation":"spawn","arguments":{"task_name":"fix_parser","assignment":{"objective":"<outcome>","read_scope":[{"path":"src/parser.rs"}],"write_scope":[{"path":"src/parser.rs"}],"acceptance_criteria":[{"id":"edit","text":"<observable result>","evidence_policy":{"kind":"source_inspection","required_evidence":"inspect:src/parser.rs"}},{"id":"findings","text":"<what to report>","evidence_policy":{"kind":"report_only"}}],"stop_condition":"<when to stop>"}}}"#,
    "\nFor several workers pass arguments.assignments, an array of these argument objects without the operation wrapper. ",
    "Results come in input order as spawned with result, or failed with tool_failure. ",
    "A refusal does not undo its siblings: never replay the batch or relaunch a success, and reconcile an uncertain attempt before a retry.\n",
    "The host delivers each worker's terminal outcome to you; one that did not complete may carry only the receipt's summary, blockers and next_action. ",
    "Take a completion up in your next substantive step, not in a round of its own. ",
    "Overlap warnings are advisory, never proof of redundancy or completion.",
);
const SPAWN_TASK_NAME: &str =
    "Task name for the new agent. Use lowercase letters, digits, and underscores; `root` is reserved.";
const SPAWN_ASSIGNMENTS: &str =
    "Independent ready spawns, each with its own task_name and assignment. Use distinct task names.";
const SPAWN_CWD: &str =
    "Optional absolute local repository directory for this child. Use it when the parent is projectless or targets another already-authorized repository. Assignment scopes then lie in that repository. Omit to inherit the selected environment's cwd. This does not add workspace roots or broaden inherited permissions.";
const SPAWNED_ATTEMPT_ID: &str = "Exact initial attempt of the spawned assignment.";
const SPAWNED_COVERAGE_ID: &str =
    "Parent-owned plan inventory ID for the dispatch; worker admission does not resolve it.";
const SPAWNED_CAPABILITIES: &str =
    "Launch-time backend/model/workspace and inherited restriction snapshot; configuration_revision binds its identity. Advisory only, never a permission grant.";
const SPAWNED_OVERLAP_WARNINGS: &str =
    "Advisory write conflicts, read/write dependencies and shared contracts between active and requested writers. Shared reads alone never warn. Warnings do not block admission or grant write authority.";
const SPAWN_RESULTS: &str = "One launch outcome per requested assignment, in input order.";

#[derive(Debug, Clone, Default)]
pub struct SpawnAgentToolOptions {
    pub hide_agent_metadata: bool,
    pub usage_hint_text: Option<String>,
}

pub fn create_spawn_agent_tool_v2(options: SpawnAgentToolOptions) -> ToolSpec {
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
    let batch = JsonSchema::object(
        BTreeMap::from([(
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

    ToolSpec::Function(ResponsesApiTool {
        name: "spawn_agent".to_string(),
        description: spawn_agent_tool_description_v2(options.usage_hint_text),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![single, batch]),
            ..JsonSchema::object(BTreeMap::new(), None, None)
        },
        output_schema: Some(
            spawn_agent_output_schema_v2(options.hide_agent_metadata).into(),
        ),
    })
}

fn spawn_agent_common_properties_v2() -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        ("assignment".into(), typed_assignment_schema()),
        (
            "cwd".into(),
            JsonSchema::string(Some(SPAWN_CWD.into())),
        ),
        (
            "service_tier".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
    ])
}

// Keep tool/assignment mechanics here; audit policy belongs to the base instructions,
// and assignment guidance belongs to protocol/src/agent_execution_guidance.rs.
fn spawn_agent_tool_description_v2(usage_hint_text: Option<String>) -> String {
    match usage_hint_text {
        Some(usage_hint_text) => format!("{SPAWN_AGENT}\n{usage_hint_text}"),
        None => SPAWN_AGENT.to_owned(),
    }
}

pub(in crate::builtin_specs::multi_agents_spec) fn spawn_agent_output_schema_v2(hide_agent_metadata: bool) -> Value {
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
    let mut spawned = json!({
        "type": "object",
        "properties": {
            "task_name": {"type": "string"},
            "assignment_id": {"type": "string"},
            "attempt_id": {"type": "string", "description": SPAWNED_ATTEMPT_ID},
            "integration_plan": integration_plan,
            "coverage_id": {"type": "string", "description": SPAWNED_COVERAGE_ID},
            "effective_capabilities": {"type": "object", "description": SPAWNED_CAPABILITIES},
            "overlap_warnings": {
                "type": "array",
                "description": SPAWNED_OVERLAP_WARNINGS,
                "items": {
                    "type": "object",
                    "properties": {
                        "assignment_id": {"type": "string"},
                        "attempt_id": {"type": "string"},
                        "task_name": {"type": ["string", "null"]},
                        "agent_path": {"type": ["string", "null"]},
                        "thread_id": {"type": ["string", "null"]},
                        "kind": {"enum": ["write_scope_conflict", "read_write_dependency", "contract_overlap"]},
                        "objective_matches": {"type": "boolean"},
                        "deliverable_overlap": {"type": "boolean"},
                        "contract_overlap": {"type": "boolean"},
                        "scope_overlap": {"type": "boolean"},
                        "existing_write_scope": write_scope,
                        "requested_write_scope": write_scope,
                        "existing_write_requested_read": dependency,
                        "requested_write_existing_read": dependency,
                        "next_action": {"type": "string"}
                    },
                    "required": ["assignment_id", "attempt_id", "task_name", "agent_path", "thread_id", "kind", "objective_matches", "deliverable_overlap", "contract_overlap", "scope_overlap", "next_action"],
                    "oneOf": [
                        {"properties": {"kind": {"const": "write_scope_conflict"}}, "required": ["existing_write_scope", "requested_write_scope"]},
                        {"properties": {"kind": {"const": "read_write_dependency"}}, "anyOf": [{"required": ["existing_write_requested_read"]}, {"required": ["requested_write_existing_read"]}]},
                        {"properties": {"kind": {"const": "contract_overlap"}}}
                    ],
                    "additionalProperties": false
                }
            }
        },
        "required": ["task_name", "assignment_id", "attempt_id", "integration_plan", "overlap_warnings"],
        "additionalProperties": false
    });
    if !hide_agent_metadata {
        spawned["properties"]["nickname"] = json!({"type": ["string", "null"]});
        spawned["required"] = json!(["task_name", "nickname", "assignment_id", "attempt_id", "integration_plan", "overlap_warnings"]);
    }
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
                        "description": SPAWN_RESULTS,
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
            }
        ]
    })
}
