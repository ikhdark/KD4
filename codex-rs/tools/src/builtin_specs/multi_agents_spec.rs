use codex_features::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

use crate::DEFAULT_READ_ONLY_AGENT_MODEL;
use crate::DEFAULT_READ_ONLY_AGENT_REASONING_EFFORT;
use crate::DEFAULT_SPAWN_AGENT_MODEL;
use crate::DEFAULT_SPAWN_AGENT_REASONING_EFFORT;


const SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION: &str =
    "Optional worker service tier: omit to use this chat's subagent tier when supported, otherwise inherit the root's live tier. `default` selects Standard, `priority` selects Fast. Set only when requested; an explicit override remains local to this worker and takes precedence over the chat preference.";
// JSON Schema patterns use ECMAScript syntax; these are the Unicode White_Space
// characters removed by Rust's str::trim (not ECMAScript's different \s set).
const TRIM_WHITESPACE: &str =
    r"\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000";
/// `message` and the aliases the V2 handler accepts for the same task text.
/// Keep these plaintext: durable objectives are rendered inside ordinary capsule
/// or history-bootstrap text, not delivered as Responses EncryptedContent.
const SPAWN_AGENT_V2_MESSAGE_FIELDS: [&str; 3] = ["message", "prompt", "instructions"];

#[derive(Debug, Clone, Default)]
pub struct SpawnAgentToolOptions {
    pub hide_agent_metadata: bool,
    pub usage_hint_text: Option<String>,
}

fn spawn_agent_default_guidance() -> String {
    format!(
        "All subagents are generic. Explicit `model` and `reasoning_effort` override the chat's selected subagent preferences independently. With neither set, read-only tasks (`message` or an `assignment` with empty `write_scope`) prefer `{DEFAULT_READ_ONLY_AGENT_MODEL}` with `{DEFAULT_READ_ONLY_AGENT_REASONING_EFFORT}` reasoning. Other assignments prefer `{DEFAULT_SPAWN_AGENT_MODEL}` with `{DEFAULT_SPAWN_AGENT_REASONING_EFFORT}` reasoning. If the read-only model is unavailable, use the general default; if that model is also unavailable, use the effective model or provider fallback with supported reasoning effort. Optional `assignment.role` selects a typed contract, never a model or permission override."
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitAgentTimeoutOptions {
    pub default_timeout_ms: i64,
    pub min_timeout_ms: i64,
    pub max_timeout_ms: i64,
}

impl Default for WaitAgentTimeoutOptions {
    fn default() -> Self {
        Self {
            default_timeout_ms: MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS,
            min_timeout_ms: MULTI_AGENT_MIN_WAIT_TIMEOUT_MS,
            max_timeout_ms: MULTI_AGENT_MAX_WAIT_TIMEOUT_MS,
        }
    }
}

impl WaitAgentTimeoutOptions {
    /// Reject an invalid explicit deadline before subscribing or publishing a wait.
    /// Omission alone selects the existing event-driven wait without a deadline.
    pub fn validate_timeout_ms(
        self,
        timeout_ms: Option<i64>,
    ) -> Result<Option<i64>, crate::FunctionCallError> {
        if let Some(ms) = timeout_ms
            && !(self.min_timeout_ms..=self.max_timeout_ms).contains(&ms)
        {
            let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                format!(
                    "wait_agent: timeout_ms must be an integer from {} through {}; no wait was started",
                    self.min_timeout_ms, self.max_timeout_ms,
                ),
            );
            failure.field_errors.push(codex_protocol::tool_failure::ToolFieldError {
                path: "/timeout_ms".into(),
                expected: format!("integer in {}..={}", self.min_timeout_ms, self.max_timeout_ms),
                correction: "Use a value in the advertised range, omit timeout_ms for event-driven waiting, or use list_agents/get_agent_task for an immediate status snapshot.".into(),
            });
            return Err(crate::FunctionCallError::structured(failure));
        }
        Ok(timeout_ms)
    }
}


pub fn create_spawn_agent_tool_v2(options: SpawnAgentToolOptions) -> ToolSpec {
    let mut properties = spawn_agent_common_properties_v2();
    let handoff_label = JsonSchema {
        pattern: Some(r"^[A-Za-z0-9_.:-]+$".to_string()),
        min_length: Some(1),
        max_length: Some(128),
        ..JsonSchema::string(None)
    };
    properties.insert(
        "compact_handoff".to_string(),
        JsonSchema {
            description: Some("For the initial message-only attempt, request one V1 JSON finding handoff with a declared scope and disposition vocabulary. Recover it with the exact assignment and attempt IDs. The handoff is a worker claim, not verification or acceptance.".into()),
            ..JsonSchema::object(
                BTreeMap::from([
                    (
                        "finding_ids".to_string(),
                        JsonSchema {
                            max_items: Some(128),
                            ..JsonSchema::array(handoff_label.clone(), Some("Unique finding IDs; may be empty.".into()))
                        },
                    ),
                    (
                        "dispositions".to_string(),
                        JsonSchema {
                            min_items: Some(1),
                            max_items: Some(32),
                            ..JsonSchema::array(handoff_label, Some("Unique allowed disposition labels.".into()))
                        },
                    ),
                ]),
                Some(vec!["finding_ids".into(), "dispositions".into()]),
                Some(crate::AdditionalProperties::Boolean(false)),
            )
        },
    );
    // Service tier is an operational override, not agent identity metadata.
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
    for alias in &SPAWN_AGENT_V2_MESSAGE_FIELDS[1..] {
        properties.insert(
            (*alias).to_string(),
            JsonSchema::string(Some("Alias for `message`.".to_string())),
        );
    }

    ToolSpec::Function(ResponsesApiTool {
        name: "spawn_agent".to_string(),
        description: spawn_agent_tool_description_v2(options.usage_hint_text),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(
                SPAWN_AGENT_V2_MESSAGE_FIELDS
                    .into_iter()
                    .chain(std::iter::once("assignment"))
                    .map(|field| JsonSchema::object(BTreeMap::new(), Some(vec![field.into()]), None))
                    .collect(),
            ),
            // Both fields are objects in the enclosing schema. Check the pair
            // independently so compact_handoff cannot hide a second task form.
            any_of: Some(
                ["assignment", "compact_handoff"]
                    .into_iter()
                    .map(|field| {
                        JsonSchema::object(
                            BTreeMap::from([(field.into(), JsonSchema::null(None))]),
                            None,
                            None,
                        )
                    })
                    .collect(),
            ),
            ..JsonSchema::object(
                properties,
                Some(vec!["task_name".to_string()]),
                Some(false.into()),
            )
        },
        output_schema: Some(
            spawn_agent_output_schema_v2(options.hide_agent_metadata).into(),
        ),
    })
}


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
                "Relative or canonical task name to message, as `task_name` from spawn_agent."
                    .to_string(),
            )),
        ),
        // `spawn_agent` takes and returns this value under the name `task_name`,
        // so a caller carrying that field forward is using this tool's own
        // vocabulary. Accepting it avoids failing the whole cell, along with any
        // unrelated work batched before the call, over a spelling.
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
        description: "Queue a message for a child or peer, or the same message for explicit targets, without starting a new turn. Batches return success, partial_success or failed with accepted_targets, failed_targets and per-recipient acknowledgments/failures; partial outcomes remain data, not permission to resend accepted recipients. Sub-agents cannot message ancestors: use publish_agent_partial_result for nonterminal evidence or dependencies when assigned a typed task; otherwise include blockers in the final answer for host delivery. Do not send routine progress or request acknowledgment. Use followup_task for new assignments, corrections requiring action, or urgent work that must start."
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
                "Agent id, or canonical task name as `task_name` from spawn_agent, to send a follow-up task to."
                    .to_string(),
            )),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "New task or correction and necessary evidence; reference unchanged context instead of resending the prior assignment.".to_string(),
            ))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "followup_task".to_string(),
        description: "Send an authorized assignment, correction requiring action, or urgent intervention to an existing non-root agent; trigger a turn if idle. If running, deliver promptly at message boundaries while sampling, or after the pending tool call completes. An accepted follow-up can include coverage_id for the parent plan inventory; acceptance does not settle it. Use send_message for information that does not require a new turn. A typed (`assignment`) agent accepts a follow-up only while its bound attempt is active. For an eligible in-scope correction to a sealed worker assignment, recover get_agent_task and use amend_agent_task before followup_task; this preserves the original receipt and write boundaries. Otherwise admit a new authorized assignment."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string(), "message".to_string()]), Some(false.into())),
        output_schema: None,
    })
}



pub fn create_wait_agent_tool_v2(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: "Wait in-turn. Supply nonempty targets (child task names or thread IDs) for selected-child completion subscriptions; completion_mode is any (default), ready, or all. Pins current producer attempts, returns durable terminal outcomes and exact result_recovery references, not deliverable acceptance. For repeated any or ready waits, remove returned terminal attempts from the next target set; pending means not returned by this call, not necessarily still running. Repeating an already-terminal target may return immediately again; include it again only for a newly admitted follow-up attempt or intentional recovery. No status polling, mailbox consumption, cursor advancement or worker cancellation; cancellation/deadline returns partial outcomes and pending obligations. Independent of unrelated mail; omit targets for the existing progress/input wait. mailbox_only:true waits for mailbox, deferred-result or new user input even when descendants settled. Default progress mode returns at the first event, not necessarily completion, or immediately when owned assignments settled. On input wake return from the exec cell and process input. Empty typed_deltas alone is not a reason to wait again. Default-mode admission bookkeeping and delivered completion events are folded internally. Acceptance and dependency waits return a distinct readiness delta when observed; input or deadlines may wake them first. Omit cursor to continue from the automatically retained position; supply one only to replay. Message content arrives on your next request."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_agent_tool_parameters_v2(options),
        output_schema: Some(wait_output_schema_v2().into()),
    })
}

pub fn create_list_agents_tool() -> ToolSpec {
    let mut properties = BTreeMap::from([(
        "path_prefix".to_string(),
        JsonSchema::string(Some(
            "Task-path prefix filter; trailing slashes are ignored. Omit to list all live agents."
                .to_string(),
        )),
    )]);
    properties.insert("compact".into(), JsonSchema::boolean(Some(
        "Omit repeated task-message previews; ordinary terminal reports stay inline and oversized reports have exact recovery. Default false.".into(),
    )));
    properties.insert("status_only".into(), JsonSchema::boolean(Some(
        "Opt in to liveness polling without task previews or completed report/surfaced-result bodies. Completed statuses become distinct completed/completed_with_surface strings with exact immutable completed_report_recovery arguments. If report retention fails, full reports remain inline. Errors and stopped reports keep their classification; only oversized report bodies move to recovery. Default false.".into(),
    )));
    properties.insert("since_revision".into(), JsonSchema::string(Some(
        "Prior visible-view revision for the same root, prefix, compact and status_only modes. An exact match returns unchanged:true with empty arrays (retain the previous visible snapshot); otherwise a replacement snapshot includes additions and deletions. Omitted task previews do not affect this revision. Omitted reports have a separate canonical completed_report_recovery identity, returned even when the visible view is unchanged.".into(),
    )));

    ToolSpec::Function(ResponsesApiTool {
        name: "list_agents".to_string(),
        description:
            "List live agents in the current root thread tree, including /root and possibly the caller. For subagent cancellation, select only the intended active descendants; do not forward every returned row to interrupt_agent. For routine liveness polling use status_only:true and reuse since_revision; terminal reports are delivered automatically. Full details remain the default for small reports; large terminal reports use exact recovery even in a full view. Recover omitted reports with completed_report_recovery through the advertised read_tool_output entrypoint; for a current snapshot request status_only:false with a targeted path_prefix and no since_revision before waking the worker just to resend text. Revisions and completed lifecycle statuses do not certify source freshness or task completion."
                .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: Some(list_agents_output_schema().into()),
    })
}


pub fn create_interrupt_agent_tool_v2() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(
            "Agent id or canonical task name to interrupt (from spawn_agent).".to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "interrupt_agent".to_string(),
        description: "Interrupt a spawned agent's current turn, if any, and return its previous status. Neither /root nor the caller itself is a valid target. The agent remains available for messages and follow-up tasks.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: Some(agent_previous_status_output_schema(
            "The agent status observed before the interrupt request was handled.",
        ).into()),
    })
}

fn agent_status_output_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "string",
                "enum": ["pending_init", "running", "interrupted", "shutdown", "not_found"]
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
                            "stop_cause": {"type": "string", "enum": ["subagent_context_budget"]}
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


fn spawn_agent_output_schema_v2(hide_agent_metadata: bool) -> Value {
    let integration_plan = json!({
        "type": "string",
        "enum": ["single_writer", "root_owned", "typed_integrator_required"]
    });
    let mut spawned = json!({
        "type": "object",
        "properties": {
            "task_name": {"type": "string"},
            "assignment_id": {"type": "string"},
            "attempt_id": {"type": "string", "description": "Exact initial attempt of the spawned assignment."},
            "integration_plan": integration_plan,
            "coverage_id": {"type": "string", "description": "Parent-owned plan inventory ID for the dispatch; worker admission does not resolve it."},
            "effective_capabilities": {"type": "object", "description": "Launch-time backend/model/workspace and inherited restriction snapshot; configuration_revision binds its identity. Advisory only, never a permission grant."},
            "overlap_warnings": {
                "type": "array",
                "description": "Advisory intersections between active and requested declared write scopes. Shared reads alone never warn. Warnings do not block admission or grant write authority.",
                "items": {
                    "type": "object",
                    "properties": {
                        "assignment_id": {"type": "string"},
                        "attempt_id": {"type": "string"},
                        "task_name": {"type": ["string", "null"]},
                        "agent_path": {"type": ["string", "null"]},
                        "thread_id": {"type": ["string", "null"]},
                        "kind": {"enum": ["write_scope_conflict"]},
                        "objective_matches": {"type": "boolean"},
                        "deliverable_overlap": {"type": "boolean"},
                        "contract_overlap": {"type": "boolean"},
                        "scope_overlap": {"type": "boolean"},
                        "existing_write_scope": {"type": "object", "properties": {"path": {"type": "string"}, "recursive": {"type": "boolean"}}, "required": ["path", "recursive"], "additionalProperties": false},
                        "requested_write_scope": {"type": "object", "properties": {"path": {"type": "string"}, "recursive": {"type": "boolean"}}, "required": ["path", "recursive"], "additionalProperties": false},
                        "next_action": {"type": "string"}
                    },
                    "required": ["assignment_id", "attempt_id", "task_name", "agent_path", "thread_id", "kind", "objective_matches", "deliverable_overlap", "contract_overlap", "scope_overlap", "existing_write_scope", "requested_write_scope", "next_action"],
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
    spawned
}


fn list_agents_output_schema() -> Value {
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
                                { "type": "string", "enum": ["completed", "completed_with_surface"] }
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
                "description": "Durable typed-task status including workspace identity and strategy, progress, lease, pending gates, stale reason, and next action."
            },
            "unresolved_descendants": {
                "type": "array",
                "items": { "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2 }
            },
            "report_retrieval": {
                "type": "array",
                "items": { "type": "object", "additionalProperties": true },
                "description": "Host-recorded child handoff kind and full-report acquisition (not_recorded, partial, complete or unknown), independent of completed lifecycle status. Complete means the full canonical bytes or root JSON value reached a native caller; it does not prove model-visible delivery, semantic review or integration. Recovery uses immutable parent-owned artifacts. Legacy unregistered handoffs are absent, not known consumed."
            },
            "revision": { "type": "string", "description": "Opaque visible-view identity, independent of omitted content; not a source or acceptance revision." },
            "unchanged": { "type": "boolean", "description": "If true retain the prior visible snapshot; empty arrays do not revoke existing failures or agents. Hidden report recovery may still change." },
            "task_text_recovery": { "type": ["string", "null"] },
            "completed_report_recovery": {
                "type": "object",
                "description": "Exact immutable terminal statuses omitted by this call, including final messages, surfaced values, and any over-budget failure or stop details. Its canonical_sha256 identifies omitted content independently of the visible revision and can change on unchanged:true. Invoke tool through its advertised namespace with these arguments and follow any continuation; the artifact is caller-thread scoped and survives later report changes or agent deletion.",
                "properties": {
                    "tool": { "type": "string", "enum": ["read_tool_output"] },
                    "arguments": {
                        "type": "object",
                        "properties": {
                            "artifact_id": { "type": "string" },
                            "selectors": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "kind": { "const": "json_pointer" },
                                        "pointer": { "const": "/agents" }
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
                    },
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



fn wait_readiness_deltas_schema(field: &str, readiness: Value) -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {(field): readiness},
            "required": [field],
            "additionalProperties": false
        },
        "minItems": 1,
        "maxItems": 1
    })
}

fn wait_output_schema_v2() -> Value {
    let acceptance_target = json!({
        "type": "object",
        "properties": {
            "assignment_id": {"type": "string"},
            "attempt_id": {"type": "string"},
            "criterion_ids": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["assignment_id", "attempt_id", "criterion_ids"],
        "additionalProperties": false
    });
    let assessment = json!({
        "type": "object",
        "properties": {
            "criterion_id": {"type": "string"},
            "satisfied": {"type": "boolean"},
            "reason": {"type": "string"}
        },
        "required": ["criterion_id", "satisfied", "reason"],
        "additionalProperties": false
    });
    let acceptance = wait_readiness_deltas_schema("acceptance_readiness", json!({
        "type": "object",
        "properties": {
            "cursor": {"type": "string", "description": "Pass as acceptance_cursor to wait for distinct satisfaction."},
            "satisfied": {"type": "boolean"},
            "observations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "target": acceptance_target,
                        "criteria": {"type": "array", "items": assessment}
                    },
                    "required": ["target", "criteria"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["cursor", "satisfied", "observations"],
        "additionalProperties": false
    }));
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
    let dependency = wait_readiness_deltas_schema("dependency_readiness", json!({
        "type": "object",
        "properties": {
            "assignment_id": {"type": "string"},
            "attempt_id": {"type": "string"},
            "revision": {"type": "integer", "description": "Observation revision, not permission to reuse authority."},
            "cursor": {"type": "string", "description": "Pass as dependency_cursor to wait for a change."},
            "ready": {"type": "boolean"},
            "blockers": {"type": "array", "items": blocker}
        },
        "required": ["assignment_id", "attempt_id", "revision", "cursor", "ready", "blockers"],
        "additionalProperties": false
    }));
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
    json!({
        "type": "object",
        "properties": {
            "message": {
                "type": "string",
                "description": "Brief wait summary without the agent's final content."
            },
            "timed_out": {
                "type": "boolean",
                "description": "Whether the wait ended at its explicit or enclosing deadline."
            },
            "completion": {
                "type": "object",
                "description": "Selected-child result: reason completed/cancelled/timed_out, mode any/ready/all, terminal outcomes with exact attempt recovery, pending bindings (or unresolved_targets during setup), acceptance:not_evaluated. Completed is lifecycle only.",
                "properties": {
                    "reason": {"enum": ["completed", "cancelled", "timed_out"]},
                    "mode": {"enum": ["any", "ready", "all"]},
                    "outcomes": {"type": "array", "items": {"type": "object", "additionalProperties": true}},
                    "pending": {"type": "array", "items": {"type": "object", "additionalProperties": true}},
                    "unresolved_targets": {"type": "array", "items": {"type": "string"}},
                    "acceptance": {"const": "not_evaluated"}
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
                            "reason": {"enum": ["cancelled", "timed_out"]},
                            "outcomes": {"type": "array", "maxItems": 0},
                            "pending": {"type": "null"}
                        },
                        "required": ["unresolved_targets"]
                    }
                ],
                "required": ["reason", "mode", "outcomes", "acceptance"],
                "additionalProperties": false
            },
            "cursor": {
                "type": ["string", "null"],
                "description": "Durable wake position. Omit cursor on ordinary progress waits to continue automatically. Supply an explicit cursor only to replay from that position; readiness modes have their own cursors."
            },
            "typed_deltas": {
                "description": "Ordinary progress deltas, or one readiness observation at index 0. Input or a deadline can wake the call before an observation.",
                "oneOf": [progress, acceptance, dependency]
            },
            "truncated_count": {
                "type": "integer",
                "description": "Number of durable deltas omitted because of retention or page limits."
            },
            "nudged_assignment_ids": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Stalled live assignments that received their one durable no-progress nudge."
            },
            "previous_delivery": {
                "type": "object",
                "description": "Recovery receipt for the previous automatic-cursor wait result; if that result was not received, read artifact_id with read_tool_output.",
                "properties": {
                    "cursor": {"type": ["string", "null"]},
                    "artifact_id": {"type": "string"},
                    "thread_id": {"type": "string"},
                    "recovery_tool": {"type": "string", "enum": ["read_tool_output"]}
                },
                "required": ["cursor", "artifact_id", "thread_id", "recovery_tool"],
                "additionalProperties": false
            }
        },
        "required": ["message", "timed_out", "cursor", "typed_deltas", "truncated_count", "nudged_assignment_ids"],
        "additionalProperties": false
    })
}

fn agent_previous_status_output_schema(previous_status_description: &str) -> Value {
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



fn spawn_agent_common_properties_v2() -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        ("assignment".into(), writable_assignment_schema()),
        (
            "model".into(),
            JsonSchema::string(Some("Optional exact model name from the effective provider catalog. Omit to use this chat's selected subagent model or the task's built-in default. This override is local to the new worker.".into())),
        ),
        (
            "reasoning_effort".into(),
            JsonSchema::string(Some("Optional reasoning effort supported by the selected model (for example `low`, `medium`, `high`, or `xhigh`). Omit to use this chat's selected subagent effort when supported, or the built-in preference for the selected model and task with a supported fallback. Independent of the model override.".into())),
        ),
        (
            "cwd".into(),
            JsonSchema::string(Some("Optional absolute local repository directory for this child. Use it when the parent is projectless or targets another already-authorized repository. Assignment scopes remain repository-relative. Omit to inherit the selected environment's cwd. This does not add workspace roots or broaden inherited permissions.".into())),
        ),
        (
            "independent_verification".to_string(),
            JsonSchema::boolean(Some("Default false. Record that the task is intentionally independent verification. Does not change write-conflict warnings, permissions, runtime profile, or acceptance.".into())),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Self-contained read-only task with facts, paths, restrictions, evidence references and stop condition. Message text never grants write authority; writable work requires assignment."
                    .to_string(),
            )),
        ),
        (
            "fork_turns".to_string(),
            JsonSchema {
                // Match the handler's trim, ASCII case folding and usize parsing.
                pattern: Some(format!(
                    r"^[{TRIM_WHITESPACE}]*(?:(?:[nN][oO][nN][eE]|[aA][lL][lL]|\+?0*[1-5])[{TRIM_WHITESPACE}]*)?$"
                )),
                ..JsonSchema::string(Some(
                    "Omit or use \"none\" for a lineage-preserving TaskCapsule fork without parent conversation; prefer this for self-contained tasks. If prior conversation is needed, use the smallest sufficient string \"1\" through \"5\". \"all\" requires the disabled-by-default full-history override.".into()
                ))
            },
        ),
        (
            "service_tier".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
    ])
}

/// Accepts the recipient under the name `spawn_agent` uses for the same value.
///
/// `spawn_agent` both takes and returns it as `task_name`, so carrying that
/// field into `send_message` is a natural reading of this API rather than an
/// invented argument. `additionalProperties: false` turned it into a hard
/// failure of the entire exec cell, discarding any work the cell had already
/// completed, so the alias is published instead of rejected.
fn task_name_alias_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "Alias for target, accepting spawn_agent's `task_name` directly.".to_string(),
    ))
}

pub fn criterion_evidence_policy_schema() -> JsonSchema {
    JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only"), json!("source_inspection"), json!("validation_execution")], Some("Declared assurance, not inferred coverage. Omission of the entire policy leaves a legacy claim unverified.".into()))),
        ("required_evidence".into(), JsonSchema::string(Some("Exact assignment required_evidence entry supporting this criterion; required for inspection/execution, omitted or null for report_only.".into())).allow_null()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], Some("Defaults to current. Current source acquisition is rehashed. Current validation_execution requires an exact required_evidence command and a matching native input-bound receipt. Relative source operands are resolved from the assignment repository root; use an absolute operand for launches from another directory. A worker's successful native exec can attach current proof only to its own declared, active attempt. Parent exec can also attach successful native evidence to matching active attempts; unbound receipts can only establish historical execution. Choose historical only for an explicitly historical execution requirement, never to weaken a current-correctness requirement.".into()))),
    ]), Some(vec!["kind".into()]), Some(false.into()))
}

fn nonblank_text_schema() -> JsonSchema {
    JsonSchema {
        min_length: Some(1),
        pattern: Some(format!("[^{TRIM_WHITESPACE}]")),
        ..JsonSchema::string(None)
    }
}

fn assignment_role_constraints() -> Vec<JsonSchema> {
    [
        ("worker", true, None),
        ("architect", false, None),
        ("explorer", false, None),
        ("reviewer", false, Some("review")),
        ("verifier", false, Some("verification")),
        ("integrator", true, Some("integration")),
    ]
    .into_iter()
    .map(|(role, writable, relation_kind)| {
        let mut properties = BTreeMap::from([
            ("role".into(), JsonSchema::string_enum(vec![json!(role)], None)),
            ("write_scope".into(), JsonSchema {
                min_items: writable.then_some(1),
                max_items: (!writable).then_some(0),
                ..JsonSchema::default()
            }),
        ]);
        let mut required = Vec::new();
        if writable {
            // The owned source criterion must bind at least one declared entry.
            properties.insert("required_evidence".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::default()
            });
        }
        // Omission selects the worker. Only workers can reference an architecture contract.
        if role != "worker" {
            required.push("role".into());
            properties.insert("architecture_contract_ref".into(), JsonSchema::null(None));
        }
        let relation = if let Some(kind) = relation_kind {
            required.push("relation".into());
            JsonSchema::object(
                BTreeMap::from([
                    ("kind".into(), JsonSchema::string_enum(vec![json!(kind)], None)),
                    ("target_assignment_ids".into(), JsonSchema {
                        max_items: (kind != "integration").then_some(1),
                        ..JsonSchema::default()
                    }),
                ]),
                None,
                None,
            )
        } else {
            // The outer relation schema requires an object when supplied.
            JsonSchema::null(None)
        };
        properties.insert("relation".into(), relation);
        JsonSchema::object(properties, (!required.is_empty()).then_some(required), None)
    })
    .collect()
}

fn writable_assignment_schema() -> JsonSchema {
    let scope = JsonSchema::object(BTreeMap::from([
        ("path".into(), JsonSchema::string(Some("Path relative to cwd's repository root, using forward slashes; no absolute paths, parent traversal, or dot components. Select another repository with cwd, never ../ scopes.".into()))),
        ("recursive".into(), JsonSchema::boolean(Some("False for one file; true includes a directory's descendants.".into()))),
    ]), Some(vec!["path".into(), "recursive".into()]), Some(false.into()));
    let scopes = JsonSchema::array(scope, None);
    let nonempty_scopes = JsonSchema {
        min_items: Some(1),
        ..scopes.clone()
    };
    let inspection = JsonSchema {
        pattern: Some(r"^inspect:[^\\]+$".into()),
        min_length: Some(8),
        ..JsonSchema::string(Some("Exact owned-source obligation: inspect:<normalized repository-relative file>, for example inspect:src/lib.rs. Use the identical string in assignment.required_evidence and the criterion's evidence_policy.required_evidence; not prose, an absolute path, a directory, or a glob.".into()))
    };
    let source_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("source_inspection")], None)),
        ("required_evidence".into(), inspection.clone()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")],
            Some("Defaults to current; current source acquisition is rehashed.".into()))),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let validation_command = JsonSchema {
        pattern: Some(r"^\[".into()),
        ..JsonSchema::string(Some("Exact argv encoded as a JSON array string. Relative source operands are resolved from the assignment repository root; use an absolute operand for launches from another directory. Include the identical string in required_evidence.".into()))
    };
    let validation_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("validation_execution")], None)),
        ("required_evidence".into(), validation_command.clone()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current")], None)),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let report_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only")], None)),
        ("required_evidence".into(), JsonSchema::null(Some("Report-only criteria do not bind native evidence.".into()))),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], None)),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let policy = JsonSchema::one_of(vec![source_policy, validation_policy, report_policy], Some(
        "Writable assignments must retain owned source_inspection. A current validation_execution criterion can additionally bind native input-bound validation evidence; other verification can be recorded as report_only.".into()));
    let criterion = JsonSchema::object(BTreeMap::from([
        ("id".into(), nonblank_text_schema()),
        ("text".into(), nonblank_text_schema()),
        ("evidence_policy".into(), policy),
    ]), Some(vec!["id".into(), "text".into(), "evidence_policy".into()]), Some(false.into()));
    let paths = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("paths")], None)),
        ("scopes".into(), nonempty_scopes.clone()),
    ]), Some(vec!["kind".into(), "scopes".into()]), Some(false.into()));
    let operations = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("create"), json!("delete"), json!("move")], None)),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let strings = JsonSchema::array(JsonSchema::string(None), None);
    let relation = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("review"), json!("verification"), json!("integration")], None)),
        ("target_assignment_ids".into(), JsonSchema {
            min_items: Some(1),
            ..strings.clone()
        }),
    ]), Some(vec!["kind".into(), "target_assignment_ids".into()]), Some(false.into()));
    let architecture_contract_ref = JsonSchema::object(BTreeMap::from([
        ("architect_assignment_id".into(), JsonSchema::string(None)),
        ("architect_attempt_id".into(), JsonSchema::string(None)),
        ("contract_version".into(), JsonSchema::integer(None)),
        ("contract_sha256".into(), JsonSchema::string(None)),
    ]), Some(vec!["architect_assignment_id".into(), "architect_attempt_id".into(), "contract_version".into(), "contract_sha256".into()]), Some(false.into()));
    JsonSchema {
        one_of: Some(assignment_role_constraints()),
        description: Some("Required for writable workers and other typed roles, mutually exclusive with message. Declare exact write scopes, typed path/create/delete/move prohibitions, nonempty assignment-specific criteria with owned source-inspection policies, required evidence, and stop condition. Source manifests and complete observed handoff deltas are verified; missing/invalid/oversized capture rejects launch. Opaque commands, external IO and nested delegation cannot enforce this footprint. Workers can run permitted builds, benchmarks and verification within their assignment; collect other results with report_only criteria. Native input-bound validation criteria are additive to owned source inspection. Root owns integration and acceptance. Historical evidence is never promoted to current correctness.".into()),
        ..JsonSchema::object(BTreeMap::from([
            ("role".into(), JsonSchema::string_enum(
                vec![json!("worker"), json!("explorer"), json!("architect"), json!("reviewer"), json!("verifier"), json!("integrator")],
                Some("Default worker. Architect, explorer, reviewer and verifier require empty write_scope. Worker and integrator require nonempty write_scope. Does not replace runtime configuration or expand permissions.".into())
            )),
            ("relation".into(), JsonSchema {
                description: Some("Required for reviewer (review) and verifier (verification) with exactly one same-root target whose current receipt is sealed, even if not accepted; integrator (integration) requires one or more distinct accepted targets. Every target must be a declared dependency. Omit for other roles.".into()),
                ..relation
            }),
            ("architecture_contract_ref".into(), JsonSchema {
                description: Some("Worker only. Exact sealed contract reference from a declared architect dependency. The worker assignment must match the normalized contract.".into()),
                ..architecture_contract_ref
            }),
            ("objective".into(), nonblank_text_schema()),
            ("acceptance_criteria".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(criterion, None)
            }),
            ("read_scope".into(), JsonSchema {
                description: Some("Primary inputs and overlap identity for this assignment. Not a read restriction: the worker may read and search any other relevant, permitted file; only write_scope and prohibitions limit changes.".into()),
                ..scopes.clone()
            }),
            ("write_scope".into(), JsonSchema { description: Some("Required array. Empty for read-only roles; worker and integrator require explicit nonempty write scope. Role-specific authorization is enforced at admission.".into()), ..scopes }),
            ("stop_condition".into(), nonblank_text_schema()),
            ("required_evidence".into(), JsonSchema::array(JsonSchema::one_of(vec![inspection, validation_command], None), Some("Writable assignments must include owned source inspection. Each entry must bind an exact source_inspection or current validation_execution criterion; report_only does not bind entries.".into()))),
            ("prohibited_changes".into(), JsonSchema::array(JsonSchema::one_of(vec![paths, operations], None), Some("Typed prohibitions only, e.g. [{\"kind\":\"delete\"},{\"kind\":\"move\"}]; omit or use [] when no extra prohibition is needed. Free-text strings are not valid write contracts.".into()))),
            ("risk_hints".into(), strings.clone()),
            ("contract_claims".into(), strings.clone()),
            ("relevant_handles".into(), JsonSchema::array(JsonSchema::one_of(vec![
                JsonSchema::object(BTreeMap::from([
                    ("kind".into(), JsonSchema::string_enum(vec!["file".into()], None)),
                    ("path".into(), JsonSchema::string(None)),
                ]), Some(vec!["kind".into(), "path".into()]), Some(false.into())),
                JsonSchema::object(BTreeMap::from([
                    ("kind".into(), JsonSchema::string_enum(vec!["symbol".into()], None)),
                    ("path".into(), JsonSchema::string(None)),
                    ("symbol".into(), JsonSchema::string(None)),
                ]), Some(vec!["kind".into(), "path".into(), "symbol".into()]), Some(false.into())),
            ], None), Some("Optional repository-relative file or symbol hints within the declared task scopes. The child receives the locators and whether their paths existed at admission. Does not grant read or write authority.".into()))),
            ("dependencies".into(), strings),
        ]), Some(vec!["objective".into(), "acceptance_criteria".into(), "read_scope".into(), "write_scope".into(), "stop_condition".into(), "required_evidence".into()]), Some(false.into()))
    }
}



// Keep tool/assignment mechanics here; audit policy belongs to the base instructions,
// and role guidance belongs to runtime-config/src/config/mod.rs.
fn spawn_agent_tool_description_v2(
    usage_hint_text: Option<String>,
) -> String {
    let default_model_guidance = spawn_agent_default_guidance();

    let tool_description = format!(
        r#"
        Spawns an agent to work on the specified task. Under `/root/task1`, task_name "task_3" creates `/root/task1/task_3`; its parent can use either name, other branches must use the full path.
Registered leaf names take precedence over compact UUIDs; use a hyphenated UUID to select a concrete thread unambiguously.
The spawned agent receives a durable task binding.
Complete accepted worker call; replace the values and add optional fields only when needed: {{"task_name":"fix_parser","assignment":{{"role":"worker","objective":"<outcome>","read_scope":[{{"path":"src/parser.rs","recursive":false}}],"write_scope":[{{"path":"src/parser.rs","recursive":false}}],"acceptance_criteria":[{{"id":"edit","text":"<observable result>","evidence_policy":{{"kind":"source_inspection","required_evidence":"inspect:src/parser.rs"}}}}],"required_evidence":["inspect:src/parser.rs"],"stop_condition":"<when to stop>"}}}}
{default_model_guidance}
Only call this tool for a concrete, bounded subtask that can run independently alongside useful local work; otherwise continue locally.
Apply the base instructions for audit/review scope, verification, validation, and completion, and applicable assignment restrictions.
Fit assignments to actual worker context, reserving reasoning/evidence/reporting space; partition by cohesive subsystems and execution paths, not just file size.
The read-only `message` must include task type, scope, exclusions, detection criteria, user restrictions, evidence and stop condition. Writable work requires `assignment` with explicit write scopes, typed prohibitions and criterion-specific source evidence policies. Never infer write authority from natural-language messages. Assign permitted worker-run builds, benchmarks and verification as additional `report_only` criteria when not covered by native input-bound evidence; ask for raw evidence and exact inputs. Native source acquisition is not semantic acceptance; root owns integration and acceptance.
Launch authorized independent assignments in the same batch, not a serial spawn loop. In exec, use bounded Promise.allSettled and retain every success and failure; failed siblings do not justify respawning successes.
Sequence only real dependencies or shared-resource conflicts. Integrate completions with the next substantive step/final, not an acknowledgment-only model round.
It can message its children and peers, but cannot message ancestors. Its final answer and terminal outcome are delivered to its parent automatically when it finishes.
Supply exactly one of read-only `message` (or its aliases) or typed `assignment`. Invalid writable contracts are rejected before execution. Workers can run commands and manage their own processes under inherited permissions, approval and validation policy. Commands are not OS-confined to assignment scopes. Message-only workers must remain read-only. Writable workers use the scope-checked patch owner, submit native assignment-specific evidence and an exact scoped change declaration; root independently reviews acceptance. The returned assignment_id and attempt_id identify the initial attempt; overlap warnings are advisory, never redundancy or completion proof.

Omitted `fork_turns` and `fork_turns="none"` create a lineage-preserving TaskCapsule fork: the capsule is the sole structured bootstrap and no parent conversation or conversation-derived capability selection is inherited. The strings "1" through "5" retain bounded history. `fork_turns="all"` is disabled by default and is only available with the configuration escape hatch."#
    );

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    tool_description
}




fn wait_agent_tool_parameters_v2(options: WaitAgentTimeoutOptions) -> JsonSchema {
    let properties = BTreeMap::from([
        (
            "acceptance".into(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(JsonSchema::object(BTreeMap::from([
                    ("assignment_id".into(), JsonSchema::string(None)),
                    ("attempt_id".into(), JsonSchema::string(None)),
                    ("criterion_ids".into(), JsonSchema {
                        min_items: Some(1),
                        ..JsonSchema::array(nonblank_text_schema(), None)
                    }),
                ]), Some(vec!["assignment_id".into(), "attempt_id".into(), "criterion_ids".into()]), Some(false.into())),
                Some("Explicit criterion selections for current caller, descendant or declared dependency attempts. Each criterion must have an explicit evidence policy. Initial call observes status; pass typed_deltas[0].acceptance_readiness.cursor as acceptance_cursor to wait for distinct satisfaction. Reuses lifecycle subscriptions, rejects stale attempts, and never cancels other work or implies whole-task completion. Only timeout_ms and acceptance_cursor may accompany this mode, except for explicit false mode flags.".into()))
            },
        ),
        (
            "acceptance_cursor".into(),
            JsonSchema::string(Some("Last delivered typed_deltas[0].acceptance_readiness.cursor; requires acceptance. Duplicate or unrelated updates do not redeliver satisfaction.".into())),
        ),
        (
            "dependencies_only".to_string(),
            JsonSchema::boolean(Some("Observe this worker's declared prerequisite authority, not child completion. Initial call returns ready/blockers; pass typed_deltas[0].dependency_readiness.cursor as dependency_cursor to wait for a change. Cannot combine with targets, completion_mode, mailbox_only:true or cursor. Stale worker attempts are rejected; input, cancellation and deadlines still wake the wait.".into())),
        ),
        (
            "dependency_cursor".to_string(),
            JsonSchema::string(Some("Last delivered typed_deltas[0].dependency_readiness.cursor. Requires dependencies_only:true; duplicate/irrelevant notifications are folded internally. Omit for an immediate authoritative observation.".into())),
        ),
        (
            "targets".to_string(),
            JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(JsonSchema::string(None), Some("Optional nonempty selected descendant task names or thread IDs. Duplicates are coalesced. Pins producer attempts at subscription; cannot combine with mailbox_only:true or cursor.".into()))
            },
        ),
        (
            "completion_mode".to_string(),
            JsonSchema::string_enum(vec![json!("any"), json!("ready"), json!("all")], Some("Requires targets. Default any returns one terminal producer; ready returns terminal producers found in the first productive scan; all waits for every selected producer. No mode accepts deliverables.".into())),
        ),
        (
            "mailbox_only".to_string(),
            JsonSchema::boolean(Some(
                "Default false. True waits only for mailbox, deferred-result or new user input; no task-state scan, maintenance nudge or cursor advancement. Cancellation and explicit deadlines still apply.".to_string(),
            )),
        ),
        (
            "timeout_ms".to_string(),
            JsonSchema {
                minimum: Some(options.min_timeout_ms.into()),
                maximum: Some(options.max_timeout_ms.into()),
                ..JsonSchema::integer(Some(format!(
                    "Explicit caller deadline in milliseconds, from {} through {}; out-of-range values are rejected before waiting. Use list_agents or get_agent_task for an immediate status snapshot. Omit to keep waiting; the default {} ms interval is internal maintenance cadence only and does not return an unchanged result.",
                    options.min_timeout_ms, options.max_timeout_ms, options.default_timeout_ms,
                )))
            },
        ),
        (
            "cursor".to_string(),
            JsonSchema::string(Some(
                "Omit to continue from the caller's automatically retained cursor. Set a cursor returned by wait_agent only to replay from that position."
                    .to_string(),
            )),
        ),
    ]);

    // The outer object owns field types and descriptions. Closed branches constrain
    // just the combinations, including explicit false flags accepted by WaitArgs.
    let mode = |required: Option<&str>, fields: &[(&str, JsonSchema)]| {
        let mut fields = fields
            .iter()
            .map(|(field, schema)| ((*field).into(), schema.clone()))
            .collect::<BTreeMap<_, _>>();
        fields.insert("timeout_ms".into(), JsonSchema::default());
        JsonSchema::object(fields, required.map(|field| vec![field.into()]), Some(false.into()))
    };
    let flag = |value| JsonSchema {
        enum_values: Some(vec![json!(value)]),
        ..JsonSchema::boolean(None)
    };
    JsonSchema {
        one_of: Some(vec![
            // Progress and mailbox-only waits have the same accepted field shape.
            mode(None, &[
                ("cursor", JsonSchema::default()),
                ("mailbox_only", JsonSchema::default()),
                ("dependencies_only", flag(false)),
            ]),
            mode(Some("targets"), &[
                ("targets", JsonSchema::default()),
                ("completion_mode", JsonSchema::default()),
                ("mailbox_only", flag(false)),
                ("dependencies_only", flag(false)),
            ]),
            mode(Some("dependencies_only"), &[
                ("dependencies_only", flag(true)),
                ("dependency_cursor", JsonSchema::default()),
                ("mailbox_only", flag(false)),
            ]),
            mode(Some("acceptance"), &[
                ("acceptance", JsonSchema::default()),
                ("acceptance_cursor", JsonSchema::default()),
                ("mailbox_only", flag(false)),
                ("dependencies_only", flag(false)),
            ]),
        ]),
        ..JsonSchema::object(properties, None, Some(false.into()))
    }
}

