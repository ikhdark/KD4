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
            ..JsonSchema::string(Some(
                "Task name for the new agent. Use lowercase letters, digits, and underscores; `root` is reserved."
                    .to_string(),
            ))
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
                    Some("Independent ready spawns, each with its own task_name and assignment. Use distinct task names.".into()),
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
            JsonSchema::string(Some("Optional absolute local repository directory for this child. Use it when the parent is projectless or targets another already-authorized repository. Assignment scopes remain repository-relative. Omit to inherit the selected environment's cwd. This does not add workspace roots or broaden inherited permissions.".into())),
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
fn spawn_agent_tool_description_v2(
    usage_hint_text: Option<String>,
) -> String {
    let tool_description = r#"
        Root only: agent_control/spawn with task_name "task_3" creates `/root/task_3`. The root can use either name; peers can message it by either.
Registered leaf names take precedence over compact UUIDs; use a hyphenated UUID to select a concrete thread unambiguously.
Every new worker receives a durable task binding and a typed task capsule as its sole structured bootstrap. No parent conversation or conversation-derived capability selection is inherited. Include relevant facts and restrictions in the assignment, bind evidence in the criteria, and use `relevant_handles` for scoped file or symbol references.
Complete accepted worker call; replace the values and add optional fields only when needed: {"operation":"spawn","arguments":{"task_name":"fix_parser","assignment":{"objective":"<outcome>","read_scope":[{"path":"src/parser.rs","recursive":false}],"write_scope":[{"path":"src/parser.rs","recursive":false}],"acceptance_criteria":[{"id":"edit","text":"<observable result>","evidence_policy":{"kind":"source_inspection","required_evidence":"inspect:src/parser.rs"}}],"required_evidence":["inspect:src/parser.rs"],"stop_condition":"<when to stop>"}}}
Complete accepted read-only call: {"operation":"spawn","arguments":{"task_name":"inspect_parser","assignment":{"objective":"Identify which parser path consumes the input","read_scope":[{"path":"src/parser.rs","recursive":false}],"write_scope":[],"acceptance_criteria":[{"id":"path","text":"Report the consumer and its source location","evidence_policy":{"kind":"report_only"}}],"required_evidence":[],"stop_condition":"Stop when the caller-to-consumer path is identified"}}}
Workers inherit the root turn's active model and reasoning effort at spawn. Do not specify a role, model or effort.
Follow the delegation policy and the applicable assignment restrictions.
Every task requires a typed `assignment`. Include the task type, scope, exclusions, detection criteria, user restrictions, evidence, and stop condition in the contract. For a general read-only task, use a nonempty `read_scope` and `write_scope: []`; use criterion-specific evidence policies, including `report_only` for narrative findings. Writable work requires explicit write scopes and owned source-inspection evidence policies. Never infer write authority from natural-language instructions. Assign permitted worker-run builds, benchmarks and verification as additional `report_only` criteria when not covered by native input-bound evidence; ask for raw evidence and exact inputs. Native source acquisition is not semantic acceptance; root owns integration and acceptance.
Use direct agent_control calls, never Code Mode.
For a batch, pass arguments.assignments: a nonempty array of complete single-spawn argument objects, not operation wrappers.
Each item goes through normal admission; results are in input order, with status spawned and result or failed and tool_failure.
An individual refusal does not roll back siblings.
Retain successes; never replay the whole batch or relaunch successes.
Reconcile uncertain attempts before any retry.
Matching spawn hooks require individual calls so each launch is checked separately.
Integrate completions with the next substantive step/final, not an acknowledgment-only model round.
Workers may message peers but cannot spawn children or message ancestors. The host delivers terminal outcomes to root. Completed reports can include final prose; for other typed outcomes rely on the receipt summary, blockers and next_action.
For each worker supply `task_name` and a valid typed `assignment`; invalid contracts are rejected before execution. Workers can run commands and manage their own processes under inherited permissions, approval and validation policy. Commands are not OS-confined to assignment scopes. Keep read-only assignments free of writes, including indirect ones; route checks that write to an authorized owner. Writable workers use the scope-checked patch owner, submit native assignment-specific evidence and an exact scoped change declaration; root independently reviews acceptance. The returned assignment_id and attempt_id identify the initial attempt; overlap warnings are advisory, never redundancy or completion proof."#;

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    tool_description.to_owned()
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
            "attempt_id": {"type": "string", "description": "Exact initial attempt of the spawned assignment."},
            "integration_plan": integration_plan,
            "coverage_id": {"type": "string", "description": "Parent-owned plan inventory ID for the dispatch; worker admission does not resolve it."},
            "coverage": {
                "type": "object",
                "properties": {
                    "kind": {"const": "delegation_inventory"},
                    "settlement": {"type": "string"}
                },
                "required": ["kind", "settlement"],
                "additionalProperties": false
            },
            "effective_capabilities": {"type": "object", "description": "Launch-time backend/model/workspace and inherited restriction snapshot; configuration_revision binds its identity. Advisory only, never a permission grant."},
            "overlap_warnings": {
                "type": "array",
                "description": "Advisory write conflicts, read/write dependencies and shared contracts between active and requested writers. Shared reads alone never warn. Warnings do not block admission or grant write authority.",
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
                        "description": "One launch outcome per requested assignment, in input order.",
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
