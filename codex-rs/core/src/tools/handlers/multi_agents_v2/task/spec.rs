//! Owns the specs of the agent task operations.

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::GateKind;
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
    "Report source URIs, raw SHA-256 and inclusive line ranges are in receipt.report_reads.sources. ",
    "source_freshness.by_source rechecks those revisions in order at lookup; unavailable includes omitted and legacy references. ",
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
    "A report_only pass requires the result, exact inputs and raw evidence or its locator. ",
    "On read-only reports the host checks named input files and path:line citations against current native reads. ",
    "Use read_files or read_file for those files and cited lines; use absolute paths across repositories. ",
    "Directory-only reports need a successful read, inspection or command result. ",
    "Otherwise use this field for a short explanation when evidence needs interpretation. ",
    "For a passing source_inspection criterion, a completed or needs_main receipt cites this attempt's recorded read automatically. ",
    "To cite a particular read, supply its criterion_evidence as evidence_ref. ",
    "The store still validates freshness and applicability; this does not infer coverage or correctness.",
);
const EVIDENCE_CALL_ID: &str = "call_id of the criterion_evidence that this attempt's read returned.";
const CHANGED_PATH: &str = "Repository-relative changed path.";
const CHANGE_SUMMARY: &str = "Concise description of the change.";
const SUBMIT_RECEIPT: &str = "Seal the calling typed agent's receipt against its bound assignment and current attempt. \
    The caller cannot select an assignment or attempt, and a sealed receipt is immutable. \
    An abandoned receipt can only report not_run criteria; it does not resolve requirements.";
const RECEIPT_RECHECK: &str = concat!(
    "Only after a source refusal: recheck and seal that draft this turn. ",
    "Map exact unresolved citation paths to replacements or use {} after acquiring missing reads.",
);
const RECEIPT_STATUS: &str = "Agent's terminal status claim.";
const RECEIPT_SUMMARY: &str = "Concise final task summary.";
const RECEIPT_CRITERIA: &str = "One result for every effective acceptance criterion.";
const RECEIPT_CHANGES: &str =
    "Only files whose change needs explaining. The host adds every other file this attempt patched.";
const RECEIPT_BLOCKERS: &str = "Blockers that prevented completion. Omit when empty.";
const RECEIPT_RISKS: &str = "Known remaining risks or uncertainties. Omit when empty.";
const RECEIPT_NEXT_ACTION: &str =
    "List all concrete follow-ups for root in this string, distinguishing independent steps from dependencies. Omit when none.";
const GATE_ATTEMPT_ID: &str = "The attempt_id that you evaluated. Any other current attempt refuses the decision.";
const SET_GATE: &str = concat!(
    "Record your verdicts on sealed attempts of workers, only to request a correction, to accept one, or for an attempt that another assignment depends on. ",
    "Review each receipt yourself first; subagents cannot set gates. ",
    "Give all verdicts that you have in one call. A stale or unsealed attempt is refused without affecting the others. ",
    "The result names each attempt's state and what remains; passed gates never complete a needs_main attempt. ",
    "To waive a pending gate use agent_control/waive_gate.",
);
const SET_GATE_ATTEMPTS: &str = "One entry per assignment.";
const SET_GATE_VERDICTS: &str = "One independently reasoned verdict per gate.";
const SET_GATE_REASON: &str = concat!(
    "The evidence for this verdict, concisely. ",
    "For executable changes, verification requires an observed run of the changed behavior. ",
    "Builds, checks and tests do not count.",
);
const AMENDED_CRITERION_TEXT: &str = "Required outcome for this criterion.";
const AMEND_REASON: &str = "Why a correction attempt is required.";
const AMEND_OBJECTIVE: &str =
    "Additional objective detail; the original objective still applies to a typed correction.";
const AMEND_CRITERIA: &str =
    "Additional acceptance criteria for a typed correction; original IDs retain their original text and evidence policy.";
const AMEND_STOP_CONDITION: &str =
    "Additional stop-condition detail; the original stop condition still applies to a typed correction.";
const WAIVE_GATE: &str = concat!(
    "Waive a pending gate with an explicit reason. ",
    "A waiver is not evidence and does not resolve requirements or replace required review, repair or verification.",
);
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
                object_schema(
                    [("call_id", JsonSchema::string(Some(EVIDENCE_CALL_ID.to_string())))],
                    &["call_id"],
                )
                .allow_null(),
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
        with_receipt_correction(object_schema(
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
        )),
    )
}

fn with_receipt_correction(full: JsonSchema) -> JsonSchema {
    let correction = object_schema(
        [
            ("draft_id", JsonSchema::string(None)),
            ("citation_paths", JsonSchema {
                description: Some(RECEIPT_RECHECK.into()),
                ..JsonSchema::object(Default::default(), None, Some(JsonSchema::string(None).into()))
            }),
        ],
        &["draft_id", "citation_paths"],
    );
    JsonSchema {
        one_of: Some(vec![full, correction]),
        ..JsonSchema::object(Default::default(), None, None)
    }
}

fn gate_attempt_schema() -> JsonSchema {
    JsonSchema::string(Some(GATE_ATTEMPT_ID.to_string()))
}

pub(super) fn set_agent_gate_spec() -> ToolSpec {
    let verdict = object_schema(
        [
            ("gate", gate_kind_schema()),
            (
                "status",
                enum_schema(super::gates::VERDICT_STATUSES.iter().map(|status| status.as_str()), None),
            ),
            (
                "reason",
                JsonSchema::string(Some(SET_GATE_REASON.to_string())),
            ),
        ],
        &["gate", "status", "reason"],
    );
    let attempt = object_schema(
        [
            ("assignment_id", assignment_id_schema()),
            ("expected_attempt_id", gate_attempt_schema()),
            (
                "verdicts",
                rows_schema(verdict, super::gates::MAX_ATTEMPT_VERDICTS, SET_GATE_VERDICTS),
            ),
        ],
        &["assignment_id", "expected_attempt_id", "verdicts"],
    );
    function_spec(
        SET_AGENT_GATE_TOOL,
        SET_GATE,
        object_schema(
            [(
                "attempts",
                rows_schema(attempt, super::gates::MAX_VERDICT_ATTEMPTS, SET_GATE_ATTEMPTS),
            )],
            &["attempts"],
        ),
    )
}

fn rows_schema(row: JsonSchema, max: usize, description: &str) -> JsonSchema {
    JsonSchema {
        min_items: Some(1),
        max_items: Some(max as u64),
        ..JsonSchema::array(row, Some(description.to_string()))
    }
}

fn gate_kind_schema() -> JsonSchema {
    enum_schema(GateKind::ALL.iter().map(|gate| gate.as_str()), None)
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
        &["id", "text"],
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
                ("gate", gate_kind_schema()),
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

fn enum_schema<'a>(
    values: impl IntoIterator<Item = &'a str>,
    description: impl Into<Option<&'static str>>,
) -> JsonSchema {
    JsonSchema::string_enum(
        values
            .into_iter()
            .map(|value| JsonValue::String(value.to_string()))
            .collect(),
        description.into().map(str::to_string),
    )
}
