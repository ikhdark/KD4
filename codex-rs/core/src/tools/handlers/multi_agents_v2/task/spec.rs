//! Owns the specs of the agent task operations.

use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::CriterionStatus;
use codex_tools::JsonSchema;
use codex_tools::ToolSpec;

use super::super::schema::function_spec;
use super::super::schema::object_schema;
use super::ABANDON_AGENT_TASK_TOOL;
use super::GET_AGENT_TASK_TOOL;
use super::JsonValue;
use super::SUBMIT_AGENT_RECEIPT_TOOL;

const GET_AGENT_TASK: &str = concat!(
    "Read a durable task of this team: result.task.current_attempt.state, result.task.receipt, evidence and recent observations. ",
    "With attempt_id you get that exact result.attempt and its sealed result.receipt; this is history, not acceptance. ",
    "Recover omitted fields with read_tool_output, the top-level artifact_id and the supplied JSON pointers; bootstrap_recovery does the same for a worker's own launch capsule. ",
    "A null receipt means unavailable. ",
    "Report source URIs, raw SHA-256 and inclusive line ranges are in receipt.report_reads.sources. ",
    "source_freshness.by_source rechecks those revisions in order at lookup; unavailable includes omitted and legacy references. ",
    "Nothing here proves integrated correctness, and worker statements are not proof.",
);
const GET_WORKER_ASSIGNMENT_ID: &str =
    "Omit for your own current task. For another one, the worker's task name or assignment ID.";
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
const RECEIPT_STATUS: &str = "Agent's terminal status claim.";
const RECEIPT_SUMMARY: &str = "Concise final task summary.";
const RECEIPT_CRITERIA: &str = "One result for every effective acceptance criterion.";
const RECEIPT_CHANGES: &str =
    "Only files whose change needs explaining. The host adds every other file this attempt patched.";
const RECEIPT_BLOCKERS: &str = "Blockers that prevented completion. Omit when empty.";
const RECEIPT_RISKS: &str = "Known remaining risks or uncertainties. Omit when empty.";
const RECEIPT_NEXT_ACTION: &str =
    "List all concrete follow-ups for root in this string, distinguishing independent steps from dependencies. Omit when none.";
const ABANDON_TASK: &str =
    "Stop a worker for good: its turn ends, its task is closed as abandoned and so is its row in your plan. Nothing it did is accepted, and the requirement behind it stays yours.";
const ABANDON_REASON: &str = "Why.";
const TASK_ASSIGNMENT_ID: &str = "The worker's task name, or its assignment ID.";

pub(super) fn get_agent_task_spec(worker: bool) -> ToolSpec {
    let assignment_id = if worker { GET_WORKER_ASSIGNMENT_ID } else { TASK_ASSIGNMENT_ID };
    let mut parameters = object_schema(
        [
            (
                "assignment_id",
                JsonSchema::string(Some(assignment_id.into())),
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

pub(super) fn abandon_agent_task_spec() -> ToolSpec {
    function_spec(
        ABANDON_AGENT_TASK_TOOL,
        ABANDON_TASK,
        object_schema(
            [
                ("target", assignment_id_schema()),
                (
                    "reason",
                    JsonSchema::string(Some(ABANDON_REASON.to_string())),
                ),
            ],
            &["target", "reason"],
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
