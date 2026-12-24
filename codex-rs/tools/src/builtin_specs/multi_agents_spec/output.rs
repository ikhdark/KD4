use super::AgentAcceptance;
use super::ChildCompletionReason;
use super::CompletedAgentStatus;
use super::CompletionMode;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::TurnExecutionStopCause;
use serde_json::Value;
use serde_json::json;

fn agent_status_output_schema() -> Value {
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


pub(super) fn spawn_agent_output_schema_v2(hide_agent_metadata: bool) -> Value {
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


pub(super) fn list_agents_output_schema() -> Value {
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

fn report_recovery_arguments(pointer: &str) -> Value {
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

pub(super) fn wait_output_schema_v2() -> Value {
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
                "description": "Selected-child result: reason completed/cancelled/timed_out, mode any/ready/all, terminal outcomes with optional whole receipt and exact attempt recovery, pending bindings (or unresolved_targets during setup), acceptance:not_evaluated. Completed is lifecycle only.",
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
                                    "description": "Complete sealed producer receipt for this exact attempt when it fits the shared byte budget. Not current acceptance or a substitute for verification.",
                                    "additionalProperties": true
                                },
                                "receipt_available": {"type": "boolean"},
                                "receipt_batch_recovery": {
                                    "type": "object",
                                    "description": "Optional complete batch of omitted sealed receipts on the first eligible outcome. Read /receipts, check delivery and match both assignment_id and attempt_id. Not acceptance.",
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
                                    "description": "Recover the exact terminal attempt and its receipt when available, independent of the current attempt or acceptance state.",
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
                "description": "Recovery receipt for the previous automatic-cursor wait result; if that result was not received, use previous_delivery.artifact_id with read_tool_output and a root JSON pointer (empty string) or exact byte ranges; follow continuations.",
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
