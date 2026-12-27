//! Owns the specs of the agent task operations.

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::CriterionEvidenceKind;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;
use codex_tools::JsonSchema;
use codex_tools::ToolSpec;

use super::super::schema::function_spec;
use super::super::schema::object_schema;
use super::ABANDON_AGENT_TASK_TOOL;
use super::AMEND_AGENT_TASK_TOOL;
use super::GET_AGENT_TASK_TOOL;
use super::JsonValue;
use super::SET_AGENT_GATE_TOOL;
use super::SUBMIT_AGENT_RECEIPT_TOOL;
use super::WAIVE_AGENT_GATE_TOOL;

const GET_AGENT_TASK: &str = concat!(
    "Read a durable task of this team: result.task.current_attempt.state, result.task.receipt, gates, evidence and recent observations. ",
    "With attempt_id you get that exact result.attempt and its sealed result.receipt; this is history, not acceptance or current gate state. ",
    "Recover omitted fields with read_tool_output, the top-level artifact_id and the supplied JSON pointers; bootstrap_recovery does the same for a worker's own launch capsule. ",
    "A null receipt means unavailable. ",
    "task.delegation_coverage separates delivery from root's verdicts on that attempt; ",
    "neither proves integrated correctness, and worker statements are not proof.",
);
const AMEND_AGENT_TASK: &str = concat!(
    "Create the one allowed correction attempt for a sealed scoped write after its review gate recorded changes_requested. ",
    "It adds to the original contract and cannot revise an original criterion or its evidence policy. ",
    "It does not notify or start the worker: send followup_task with the new attempt_id to run the correction. ",
    "The one-correction limit is per assignment; it does not limit authorized repair or requested reviews. ",
    "Keep unresolved obligations open.",
);
const GET_WORKER_ASSIGNMENT_ID: &str = concat!(
    "Omit for your own current task. ",
    "Supply the assignment UUID for another task or with attempt_id.",
);
const GET_OBSERVATION_LIMIT: &str =
    "Number of newest observations to return. Defaults to 20; capped at 100.";
const GET_ATTEMPT_ID: &str =
    "Optional exact producer attempt from a completion result_recovery reference.";
const RECEIPT_CRITERION_ID: &str =
    "Acceptance-criterion id from the current effective contract, including original criteria and any additions.";
const RECEIPT_CRITERION_STATUS: &str = "Result for this acceptance criterion.";
const RECEIPT_CRITERION_EVIDENCE: &str = concat!(
    "For report_only, give the actual result, exact inputs and raw evidence or its locator. ",
    "Otherwise use this field for a short explanation when evidence needs interpretation. ",
    "For passing criteria, automatic citation covers unambiguous owned source inspections on completed or needs_main receipts, and current validation executions on completed receipts only. ",
    "An empty validation_call_ids disables it. ",
    "For ambiguous evidence or other required native proof, supply evidence_ref.call_id. ",
    "The store still validates freshness and applicability; this does not infer coverage or correctness.",
);
const EVIDENCE_CALL_ID: &str =
    "Successful owned validation ID; automatically included in the receipt's validation call list.";
const EVIDENCE_WORKSPACE_ID: &str = "Omit to use the bound assignment's workspace.";
const EVIDENCE_EPOCH: &str = "Omit to use the validation call's recorded end_epoch.";
const EVIDENCE_KIND: &str =
    "Omit to use the recorded producer kind. Source inspection proves a complete hash-bound read, not semantic correctness; execution alone does not establish test coverage or deployment.";
const CHANGED_PATH: &str = "Repository-relative changed path.";
const CHANGE_SUMMARY: &str = "Concise description of the change.";
const SUBMIT_RECEIPT: &str = "Seal the calling typed agent's receipt against its bound assignment and current attempt. \
    The caller cannot select an assignment or attempt, and a sealed receipt is immutable. \
    An abandoned receipt can only report not_run criteria; it does not resolve requirements.";
const RECEIPT_STATUS: &str = "Agent's terminal status claim.";
const RECEIPT_SUMMARY: &str = "Concise final task summary.";
const RECEIPT_CRITERIA: &str = "One result for every effective acceptance criterion.";
const RECEIPT_CHANGES: &str =
    "Only files whose change needs explaining. The host adds every other file this attempt patched.";
const RECEIPT_VALIDATION_CALLS: &str =
    "Additional completed validation call IDs owned by this attempt. Omit for automatic citation; a listed ID may disambiguate. An explicit empty list does not infer missing criterion references.";
const RECEIPT_BLOCKERS: &str = "Blockers that prevented completion. Omit when empty.";
const RECEIPT_RISKS: &str = "Known remaining risks or uncertainties. Omit when empty.";
const RECEIPT_NEXT_ACTION: &str =
    "List all concrete follow-ups for root in this string, distinguishing independent steps from dependencies. Omit when none.";
const GATE_ATTEMPT_ID: &str =
    "Exact target attempt_id from the task you evaluated. Stale verdicts are rejected; recover and evaluate the current attempt before retrying.";
const SET_GATE: &str =
    "Submit evidence-backed gate verdicts. When several workers are already evaluated, send all their verdicts in one call with attempts. Each result names the attempt state and what remains; passed gates never complete a needs_main attempt. Subagents cannot seal gates; root must independently review their receipts. Use agent_control/waive_gate for permitted soft-gate waivers.";
const SET_GATE_KIND: &str = "Gate kind to evaluate.";
const SET_GATE_STATUS: &str = "Gate verdict. Waived is intentionally unavailable here.";
const SET_GATE_REASON: &str = "Concise evidence-backed reason for the verdict.";
const SET_GATE_VERDICTS: &str = concat!(
    "One independently reasoned verdict per distinct gate on this exact sealed attempt. ",
    "Results are ordered and may include failures after some verdicts were recorded. ",
    "Reconcile missing or uncertain results against the task before retrying.",
);
const SET_GATE_ATTEMPTS: &str = concat!(
    "Verdicts for up to 16 sealed attempts that you have already evaluated, one row per assignment. ",
    "Rows are recorded in order; a stale or unsealed attempt fails only its own row.",
);
const _: () = assert!(super::gates::MAX_BATCH_ATTEMPTS == 16);
const AMENDED_CRITERION_TEXT: &str = "Required outcome for this criterion.";
const AMEND_REASON: &str = "Why a correction attempt is required.";
const AMEND_OBJECTIVE: &str =
    "Additional objective detail; the original objective still applies to a typed correction.";
const AMEND_CRITERIA: &str =
    "Additional acceptance criteria for a typed correction; original IDs retain their original text and evidence policy.";
const AMEND_STOP_CONDITION: &str =
    "Additional stop-condition detail; the original stop condition still applies to a typed correction.";
const WAIVE_GATE: &str = concat!(
    "Waive a pending soft review or verification gate with an explicit reason. ",
    "Other gate kinds cannot be waived. ",
    "A waiver is not evidence and does not resolve requirements or replace required review, repair or verification.",
);
const WAIVE_GATE_KIND: &str = "Pending soft gate to waive.";
const WAIVE_GATE_REASON: &str = "Why the gate is safe to waive.";
const ABANDON_TASK: &str = "Seal the assignment's current active attempt as abandoned and release its \
    task lease. When settling redundant work, supply expected_attempt_id to avoid abandoning a replacement attempt. \
    This releases occupancy only. No evidence is accepted and no original requirement or delegation coverage is resolved.";
const ABANDON_ATTEMPT_ID: &str =
    "Optional exact attempt ID the caller intends to abandon; a changed attempt is refused without abandonment.";
const ABANDON_REASON: &str = "Why the active task is being abandoned.";
const TASK_ASSIGNMENT_ID: &str = "UUIDv7 assignment identifier returned by agent_control/spawn.";

pub(super) fn get_agent_task_spec(worker: bool) -> ToolSpec {
    let assignment_id = if worker { GET_WORKER_ASSIGNMENT_ID } else { TASK_ASSIGNMENT_ID };
    let mut parameters = object_schema(
        [
            (
                "assignment_id",
                JsonSchema::string(Some(assignment_id.into())),
            ),
            (
                "observation_limit",
                JsonSchema {
                    minimum: Some(0.into()),
                    maximum: Some(usize::MAX.into()),
                    ..JsonSchema::integer(Some(GET_OBSERVATION_LIMIT.into()))
                }.allow_null(),
            ),
            (
                "attempt_id",
                JsonSchema::string(Some(GET_ATTEMPT_ID.into())).allow_null(),
            ),
        ],
        if worker { &[] } else { &["assignment_id"] },
    );
    if worker {
        // Exact history always needs both identifiers, including for the caller.
        parameters.any_of = Some(vec![
            JsonSchema::object(Default::default(), Some(vec!["assignment_id".into()]), None),
            JsonSchema::object(
                [("attempt_id".into(), JsonSchema::null(None))].into(),
                None,
                None,
            ),
        ]);
    }
    function_spec(GET_AGENT_TASK_TOOL, GET_AGENT_TASK, parameters)
}

pub(super) fn submit_agent_receipt_spec() -> ToolSpec {
    let criterion_result = object_schema(
        [
            (
                "criterion_id",
                JsonSchema::string(Some(RECEIPT_CRITERION_ID.to_string())),
            ),
            (
                "status",
                enum_schema(
                    CriterionStatus::ALL.iter().map(|status| status.as_str()),
                    RECEIPT_CRITERION_STATUS,
                ),
            ),
            (
                "evidence",
                JsonSchema::string(Some(RECEIPT_CRITERION_EVIDENCE.to_string())).allow_null(),
            ),
            (
                "evidence_ref",
                object_schema([
                    ("call_id", JsonSchema::string(Some(EVIDENCE_CALL_ID.to_string()))),
                    ("workspace_id", JsonSchema::string(Some(EVIDENCE_WORKSPACE_ID.to_string())).allow_null()),
                    ("evidence_epoch", JsonSchema {
                        minimum: Some(0.into()),
                        maximum: Some(u64::MAX.into()),
                        ..JsonSchema::integer(Some(EVIDENCE_EPOCH.into()))
                    }.allow_null()),
                    ("kind", enum_schema(CriterionEvidenceKind::ALL.iter().map(|kind| kind.as_str()), EVIDENCE_KIND).allow_null()),
                ], &["call_id"]).allow_null(),
            ),
        ],
        &["criterion_id", "status"],
    );
    let declared_change = object_schema(
        [
            (
                "path",
                JsonSchema::string(Some(CHANGED_PATH.to_string())),
            ),
            (
                "summary",
                JsonSchema::string(Some(CHANGE_SUMMARY.to_string())),
            ),
        ],
        &["path", "summary"],
    );

    function_spec(
        SUBMIT_AGENT_RECEIPT_TOOL,
        SUBMIT_RECEIPT,
        object_schema(
            [
                (
                    "status",
                    enum_schema(
                        AgentStatusClaim::ALL.iter().map(|status| status.as_str()),
                        RECEIPT_STATUS,
                    ),
                ),
                (
                    "summary",
                    JsonSchema::string(Some(RECEIPT_SUMMARY.to_string())),
                ),
                (
                    "criterion_results",
                    JsonSchema::array(
                        criterion_result,
                        Some(RECEIPT_CRITERIA.to_string()),
                    ),
                ),
                (
                    "declared_changes",
                    JsonSchema::array(
                        declared_change,
                        Some(RECEIPT_CHANGES.to_string()),
                    ),
                ),
                (
                    "validation_call_ids",
                    string_array_schema(RECEIPT_VALIDATION_CALLS).allow_null(),
                ),
                (
                    "blockers",
                    string_array_schema(RECEIPT_BLOCKERS),
                ),
                (
                    "risks",
                    string_array_schema(RECEIPT_RISKS),
                ),
                (
                    "next_action",
                    JsonSchema::string(Some(RECEIPT_NEXT_ACTION.to_string())).allow_null(),
                ),
            ],
            &["status", "summary", "criterion_results"],
        ),
    )
}

fn gate_attempt_schema() -> JsonSchema {
    JsonSchema::string(Some(GATE_ATTEMPT_ID.to_string()))
}

pub(super) fn set_agent_gate_spec() -> ToolSpec {
    let [gate, status, reason] = verdict_properties(/* batch */ false);
    let single = object_schema(
        [
            ("assignment_id", assignment_id_schema()),
            ("expected_attempt_id", gate_attempt_schema()),
            gate,
            status,
            reason,
        ],
        &["assignment_id", "expected_attempt_id", "gate", "status", "reason"],
    );
    let verdict = object_schema(
        verdict_properties(/* batch */ true),
        &["gate", "status", "reason"],
    );
    let batch = object_schema(
        [
            ("assignment_id", assignment_id_schema()),
            ("expected_attempt_id", gate_attempt_schema()),
            (
                "verdicts",
                JsonSchema {
                    min_items: Some(1),
                    max_items: Some(super::gates::MAX_BATCH_VERDICTS as u64),
                    ..JsonSchema::array(verdict, Some(SET_GATE_VERDICTS.to_string()))
                },
            ),
        ],
        &["assignment_id", "expected_attempt_id", "verdicts"],
    );
    let attempts = object_schema(
        [(
            "attempts",
            JsonSchema {
                min_items: Some(1),
                max_items: Some(super::gates::MAX_BATCH_ATTEMPTS as u64),
                ..JsonSchema::array(batch.clone(), Some(SET_GATE_ATTEMPTS.to_string()))
            },
        )],
        &["attempts"],
    );
    function_spec(
        SET_AGENT_GATE_TOOL,
        SET_GATE,
        JsonSchema {
            one_of: Some(vec![single, batch, attempts]),
            ..JsonSchema::object(Default::default(), None, None)
        },
    )
}

fn verdict_properties(batch: bool) -> [(&'static str, JsonSchema); 3] {
    [
        (
            "gate",
            enum_schema(GateKind::ALL.iter().map(|gate| gate.as_str()), SET_GATE_KIND),
        ),
        (
            "status",
            enum_schema(
                GateStatus::ALL
                    .iter()
                    .copied()
                    .filter(|status| {
                        if batch {
                            super::gates::is_batch_status(*status)
                        } else {
                            *status != GateStatus::Waived
                        }
                    })
                    .map(GateStatus::as_str),
                SET_GATE_STATUS,
            ),
        ),
        (
            "reason",
            JsonSchema::string(Some(SET_GATE_REASON.to_string())),
        ),
    ]
}

pub(super) fn amend_agent_task_spec() -> ToolSpec {
    let criterion = object_schema(
        [
            (
                "evidence_policy",
                codex_tools::builtin_specs::criterion_evidence_policy_schema(),
            ),
            (
                "id",
                JsonSchema::string(Some("Stable criterion id.".to_string())),
            ),
            (
                "text",
                JsonSchema::string(Some(AMENDED_CRITERION_TEXT.to_string())),
            ),
        ],
        &["id", "text", "evidence_policy"],
    );
    function_spec(
        AMEND_AGENT_TASK_TOOL,
        AMEND_AGENT_TASK,
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "reason",
                    JsonSchema::string(Some(AMEND_REASON.to_string())),
                ),
                (
                    "objective",
                    JsonSchema::string(Some(AMEND_OBJECTIVE.to_string())),
                ),
                (
                    "acceptance_criteria",
                    JsonSchema::array(
                        criterion,
                        Some(AMEND_CRITERIA.to_string()),
                    ),
                ),
                (
                    "stop_condition",
                    JsonSchema::string(Some(AMEND_STOP_CONDITION.to_string())),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

pub(super) fn waive_agent_gate_spec() -> ToolSpec {
    function_spec(
        WAIVE_AGENT_GATE_TOOL,
        WAIVE_GATE,
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                ("expected_attempt_id", gate_attempt_schema()),
                (
                    "gate",
                    enum_schema(
                        GateKind::ALL.iter().copied().filter(|gate| gate.is_waivable()).map(GateKind::as_str),
                        WAIVE_GATE_KIND,
                    ),
                ),
                (
                    "reason",
                    JsonSchema::string(Some(WAIVE_GATE_REASON.to_string())),
                ),
            ],
            &["assignment_id", "expected_attempt_id", "gate", "reason"],
        ),
    )
}

pub(super) fn abandon_agent_task_spec() -> ToolSpec {
    function_spec(
        ABANDON_AGENT_TASK_TOOL,
        ABANDON_TASK,
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "expected_attempt_id",
                    JsonSchema::string(Some(ABANDON_ATTEMPT_ID.to_string())),
                ),
                (
                    "reason",
                    JsonSchema::string(Some(ABANDON_REASON.to_string())),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

pub(super) fn assignment_id_schema() -> JsonSchema {
    JsonSchema::string(Some(TASK_ASSIGNMENT_ID.to_string()))
}

pub(super) fn string_array_schema(description: &str) -> JsonSchema {
    JsonSchema::array(JsonSchema::string(None), Some(description.to_string()))
}

fn enum_schema<'a>(values: impl IntoIterator<Item = &'a str>, description: &str) -> JsonSchema {
    JsonSchema::string_enum(
        values
            .into_iter()
            .map(|value| JsonValue::String(value.to_string()))
            .collect(),
        Some(description.to_string()),
    )
}
