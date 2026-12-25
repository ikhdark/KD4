//! Owns the spec of the tool that waits for agents.

use std::collections::BTreeMap;

use codex_features::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
use serde_json::json;

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use super::assignment::nonblank_text_schema;
use crate::builtin_specs::multi_agents_spec::AgentAcceptance;
use crate::builtin_specs::multi_agents_spec::ChildCompletionReason;
use crate::builtin_specs::multi_agents_spec::output::report_recovery_arguments;
use serde_json::Value;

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
                    "agent_team/wait: timeout_ms must be an integer from {} through {}; no wait was started",
                    self.min_timeout_ms, self.max_timeout_ms,
                ),
            );
            failure.field_errors.push(codex_protocol::tool_failure::ToolFieldError {
                path: "/timeout_ms".into(),
                expected: format!("integer in {}..={}", self.min_timeout_ms, self.max_timeout_ms),
                correction: "Use a value in the advertised range, omit timeout_ms for event-driven waiting, or use agent_team/list/agent_task/get for an immediate status snapshot.".into(),
            });
            return Err(crate::FunctionCallError::structured(failure));
        }
        Ok(timeout_ms)
    }
}

pub fn create_wait_agent_tool_v2(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: "Wait in-turn. Supply nonempty targets (bound descendant task names or thread IDs) for selected-child completion subscriptions; completion_mode is any (default), ready, or all. Pins current assignment attempts and returns durable terminal outcomes with exact agent_task/get recovery by assignment_id and attempt_id, not deliverable acceptance. Use the complete sealed receipt in outcome.receipt when present; for multiple omitted receipts use receipt_batch_recovery on the first receipt_available outcome lacking a receipt when provided. Pass its arguments to read_tool_output (/receipts), check coverage and match assignment_id and attempt_id. Use result_recovery for individual gaps, not to refetch the same evidence. For repeated any or ready waits, remove returned terminal attempts from the next target set; pending means not returned by this call, not necessarily still running. Repeating an already-terminal target may return immediately again; include it again only for a newly opened attempt or intentional recovery. No status polling, mailbox consumption, cursor advancement or worker cancellation; cancellation/deadline returns partial outcomes and pending obligations. Independent of unrelated mail; omit targets for the existing progress/input wait. mailbox_only:true waits for mailbox, deferred-result or new user input even when descendants settled. Default progress mode returns at the first event, not necessarily completion, or immediately when owned assignments settled. On input wake process the new input. Empty typed_deltas alone is not a reason to wait again. Default-mode admission bookkeeping and delivered completion events are folded internally. Acceptance and dependency waits return a distinct readiness delta when observed; input or deadlines may wake them first. Omit cursor to continue from the automatically retained position; supply one only to replay. Message content arrives on your next request."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_agent_tool_parameters_v2(options),
        output_schema: Some(wait_output_schema_v2().into()),
    })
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
            JsonSchema::string_enum(CompletionMode::ALL.map(|mode| json!(mode)).into(), Some("Requires targets. Default any returns one terminal producer; ready returns terminal producers found in the first productive scan; all waits for every selected producer. No mode accepts deliverables.".into())),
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
                    "Explicit caller deadline in milliseconds, from {} through {}; out-of-range values are rejected before waiting. Use agent_team/list or agent_task/get for an immediate status snapshot. Omit to keep waiting; the default {} ms interval is internal maintenance cadence only and does not return an unchanged result.",
                    options.min_timeout_ms, options.max_timeout_ms, options.default_timeout_ms,
                )))
            },
        ),
        (
            "cursor".to_string(),
            JsonSchema::string(Some(
                "Omit to continue from the caller's automatically retained cursor. Set a cursor returned by agent_team/wait only to replay from that position."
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

pub(in crate::builtin_specs::multi_agents_spec) fn wait_output_schema_v2() -> Value {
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
