use codex_features::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
use codex_features::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

mod assignment;
mod output;

pub use assignment::criterion_evidence_policy_schema;
use assignment::typed_assignment_schema;
use output::agent_previous_status_output_schema;
use output::list_agents_output_schema;
use output::spawn_agent_output_schema_v2;
use output::wait_output_schema_v2;

const SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION: &str =
    "Optional worker service tier: omit for Standard on read-only workers or to inherit the root's live tier on writable workers when supported. `default` selects Standard; `priority` selects Fast. Set only when requested; an explicit override remains local to this worker.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    #[default]
    Any,
    Ready,
    All,
}

impl CompletionMode {
    const ALL: [Self; 3] = [Self::Any, Self::Ready, Self::All];
}

#[derive(Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletedAgentStatus {
    Completed,
    CompletedWithSurface,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildCompletionReason {
    Completed,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAcceptance {
    NotEvaluated,
    UnverifiedUntilEvidenceAssessed,
}

#[derive(Debug, Clone, Default)]
pub struct SpawnAgentToolOptions {
    pub hide_agent_metadata: bool,
    pub usage_hint_text: Option<String>,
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
                "Relative or canonical task name to message, as `task_name` from agent_control/spawn."
                    .to_string(),
            )),
        ),
        // Preserve the task_name spelling returned by agent_control/spawn.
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
        description: "Queue a message for a child or peer, or the same message for explicit targets, without starting a new turn. Batches return success, partial_success or failed with accepted_targets, failed_targets and per-recipient acknowledgments/failures; partial outcomes remain data, not permission to resend accepted recipients. Sub-agents cannot message ancestors: use agent_task/publish for nonterminal evidence or dependencies when assigned a typed task; otherwise report blockers in the terminal handoff (in the receipt for typed work). Do not send routine progress or request acknowledgment. The root can use followup_task for in-scope corrections or urgent instructions on an active typed attempt."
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
                "Agent id, or canonical task name as `task_name` from agent_control/spawn, to send a follow-up task to."
                    .to_string(),
            )),
        ),
        (
            "assignment_id".to_string(),
            JsonSchema::string(Some(
                "Exact assignment UUID bound to the target; use the ID from agent_control/spawn or agent_task/get.".into(),
            )),
        ),
        (
            "attempt_id".to_string(),
            JsonSchema::string(Some(
                "Exact active attempt UUID bound to the target; after an amendment, use the new attempt ID.".into(),
            )),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Instructions or evidence within the bound assignment. This message cannot replace the contract or authorize new work.".into(),
            ))
            .with_encrypted(),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "followup_task".to_string(),
        description: "Root only: send an authorized in-scope correction or urgent instruction to an existing non-root agent's exact active typed attempt; trigger a turn if idle. If running, deliver promptly at message boundaries while sampling, or after the pending tool call completes. An accepted follow-up can include coverage_id for the parent plan inventory; acceptance does not settle it. Use send_message for information that does not require a new turn. For the single correction to an initial sealed scoped write after review changes_requested, recover agent_task/get and use agent_control/amend, then pass the assignment_id and exact new attempt_id; this preserves the original receipt and write boundaries. Use agent_control/spawn for a new authorized assignment; followup_task cannot open a new assignment."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["target".into(), "assignment_id".into(), "attempt_id".into(), "message".into()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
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
        "Opt in to liveness polling without task previews or completed report/surfaced-result bodies. Completed statuses become distinct completed/completed_with_surface strings with exact immutable completed_report_recovery arguments. If report retention fails, full reports remain inline. Errors and stopped reports keep their classification; report offloading depends on aggregate size. Default false.".into(),
    )));
    properties.insert("since_revision".into(), JsonSchema::string(Some(
        "Prior visible-view revision for the same root, prefix, compact and status_only modes. An exact match returns unchanged:true with empty arrays (retain the previous visible snapshot); otherwise a replacement snapshot includes additions and deletions. Omitted task previews do not affect this revision. Omitted reports have a separate canonical completed_report_recovery identity, returned even when the visible view is unchanged.".into(),
    )));

    ToolSpec::Function(ResponsesApiTool {
        name: "list_agents".to_string(),
        description:
            "List live agents in the current root thread tree, including /root and possibly the caller. For subagent cancellation, select only the intended active descendants; do not forward every returned row to agent_control/interrupt. For routine liveness polling use status_only:true and reuse since_revision; terminal reports are delivered automatically. Full views can offload terminal reports for exact recovery when their aggregate exceeds the budget. Recover omitted reports with completed_report_recovery through the advertised read_tool_output entrypoint; for a current snapshot request status_only:false with a targeted path_prefix and no since_revision before waking the worker just to resend text. Revisions and completed lifecycle statuses do not certify source freshness or task completion."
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
            "Agent id or canonical task name to interrupt (from agent_control/spawn).".to_string(),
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

/// Accept the spawn result's task_name in direct messages and follow-ups.
fn task_name_alias_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "Alias for target, accepting task_name from agent_control/spawn directly.".to_string(),
    ))
}

fn nonblank_text_schema() -> JsonSchema {
    JsonSchema {
        min_length: Some(1),
        pattern: Some(codex_protocol::validation::nonblank_text_schema_pattern()),
        ..JsonSchema::string(None)
    }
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

