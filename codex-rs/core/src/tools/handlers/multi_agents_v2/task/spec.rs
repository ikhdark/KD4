use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;

use super::ABANDON_AGENT_TASK_TOOL;
use super::AMEND_AGENT_TASK_TOOL;
use super::GET_AGENT_TASK_TOOL;
use super::JsonValue;
use super::SET_AGENT_GATE_TOOL;
use super::SUBMIT_AGENT_RECEIPT_TOOL;
use super::WAIVE_AGENT_GATE_TOOL;

pub(super) fn get_agent_task_spec() -> ToolSpec {
    function_spec(
        GET_AGENT_TASK_TOOL,
        "Read a durable task. In the full result, use result.task.current_attempt.state, result.task.receipt, and result.task for gates, evidence and recent observations. \
         With attempt_id, recover that exact result.attempt and its sealed result.receipt at the top level, even after a follow-up; this historical result is not acceptance or current gate state. \
         Workers with a review relation use their OWN assignment_id for the compact \
         target handoff. Recover only needed contract, receipt or evidence fields \
         with read_tool_output using canonical_recovery.artifact_id and the supplied JSON pointers. \
         A typed worker reading its own task may get the original launch capsule separately: use \
         read_tool_output with bootstrap_recovery.artifact_id and its json_pointer to read it exactly. \
         The assignment and current attempt remain the effective contract inputs. \
         Summaries and worker declarations are not proof or workspace-freshness claims; null \
         receipts mean unavailable. Current attempts are separate from pinned admission provenance. \
         Handoffs include no transcripts. Root and active subagents may read tasks in this team.",
        object_schema(
            [
                (
                    "assignment_id",
                    JsonSchema::string(Some(
                        "UUIDv7 assignment identifier from agent_control/spawn; use your own ID for evaluation handoffs.".to_string(),
                    )),
                ),
                (
                    "observation_limit",
                    JsonSchema {
                        minimum: Some(0.into()),
                        maximum: Some(usize::MAX.into()),
                        ..JsonSchema::integer(Some(
                            "Number of newest observations to return. Defaults to 20; capped at 100.".into(),
                        ))
                    }.allow_null(),
                ),
                (
                    "attempt_id",
                    JsonSchema::string(Some("Optional exact producer attempt from a completion result_recovery reference.".into())).allow_null(),
                ),
            ],
            &["assignment_id"],
        ),
    )
}

pub(super) fn submit_agent_receipt_spec() -> ToolSpec {
    let criterion_result = object_schema(
        [
            (
                "criterion_id",
                JsonSchema::string(Some(
                    "Acceptance-criterion id from the current effective contract, including original criteria and any additions.".to_string(),
                )),
            ),
            (
                "status",
                enum_schema(
                    ["passed", "failed", "not_run"],
                    "Result for this acceptance criterion.",
                ),
            ),
            (
                "evidence",
                JsonSchema::string(Some(
                    "Optional short explanation when evidence needs interpretation. For passing criteria, automatic citation covers unambiguous owned source inspections on completed or needs_main receipts, and current validation executions on completed receipts only. An empty validation_call_ids disables it. Supply evidence_ref for other required native proof. The store still validates freshness and applicability; this does not infer coverage or correctness.".to_string(),
                )).allow_null(),
            ),
            (
                "evidence_ref",
                object_schema([
                    ("call_id", JsonSchema::string(Some("Successful owned validation ID; automatically included in the receipt's validation call list.".to_string()))),
                    ("workspace_id", JsonSchema::string(Some("Omit to use the bound assignment's workspace.".to_string())).allow_null()),
                    ("evidence_epoch", JsonSchema {
                        minimum: Some(0.into()),
                        maximum: Some(u64::MAX.into()),
                        ..JsonSchema::integer(Some("Omit to use the validation call's recorded end_epoch.".into()))
                    }.allow_null()),
                    ("kind", enum_schema(["validation_execution", "source_inspection"], "Omit to use the recorded producer kind. Source inspection proves a complete hash-bound read, not semantic correctness; execution alone does not establish test coverage or deployment.").allow_null()),
                ], &["call_id"]).allow_null(),
            ),
        ],
        &["criterion_id", "status"],
    );
    let declared_change = object_schema(
        [
            (
                "path",
                JsonSchema::string(Some("Repository-relative changed path.".to_string())),
            ),
            (
                "summary",
                JsonSchema::string(Some("Concise description of the change.".to_string())),
            ),
        ],
        &["path", "summary"],
    );

    function_spec(
        SUBMIT_AGENT_RECEIPT_TOOL,
        "Seal the calling typed agent's receipt against its bound assignment and current attempt. \
         The caller cannot select an assignment or attempt, and a sealed receipt is immutable. \
         An abandoned receipt can only report not_run criteria; it does not resolve requirements.",
        object_schema(
            [
                (
                    "status",
                    enum_schema(
                        [
                            "completed",
                            "needs_main",
                            "blocked",
                            "failed",
                            "violated",
                            "abandoned",
                        ],
                        "Agent's terminal status claim.",
                    ),
                ),
                (
                    "summary",
                    JsonSchema::string(Some("Concise final task summary.".to_string())),
                ),
                (
                    "criterion_results",
                    JsonSchema::array(
                        criterion_result,
                        Some("One result for every effective acceptance criterion.".to_string()),
                    ),
                ),
                (
                    "declared_changes",
                    JsonSchema::array(
                        declared_change,
                        Some("Repository changes attributed to this attempt.".to_string()),
                    ),
                ),
                (
                    "validation_call_ids",
                    string_array_schema(
                        "Additional completed validation call IDs owned by this attempt. Omit for automatic citation; a listed ID may disambiguate. An explicit empty list does not infer missing criterion references.",
                    ).allow_null(),
                ),
                (
                    "blockers",
                    string_array_schema("Blockers that prevented completion. Omit when empty."),
                ),
                (
                    "risks",
                    string_array_schema("Known remaining risks or uncertainties. Omit when empty."),
                ),
                (
                    "next_action",
                    JsonSchema::string(Some(
                        "Include only when the root agent needs a concrete follow-up action."
                            .to_string(),
                    )).allow_null(),
                ),
            ],
            &["status", "summary", "criterion_results", "declared_changes"],
        ),
    )
}

pub(super) fn set_agent_gate_spec() -> ToolSpec {
    function_spec(
        SET_AGENT_GATE_TOOL,
        "Submit an evidence-backed gate verdict. Subagents cannot seal gates; root must independently review their receipts. Use agent_control/waive_gate for permitted soft-gate waivers.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                ("expected_attempt_id", JsonSchema::string(Some("Exact target attempt_id from the task or cold review context you evaluated. Stale verdicts are rejected; recover and evaluate the current attempt before retrying.".to_string()))),
                (
                    "gate",
                    enum_schema(
                        ["risk", "review", "verification", "mutation", "ownership"],
                        "Gate kind to evaluate.",
                    ),
                ),
                (
                    "status",
                    enum_schema(
                        [
                            "pending",
                            "passed",
                            "changes_requested",
                            "failed",
                            "violated",
                        ],
                        "Gate verdict. Waived is intentionally unavailable here.",
                    ),
                ),
                (
                    "reason",
                    JsonSchema::string(Some(
                        "Concise evidence-backed reason for the verdict.".to_string(),
                    )),
                ),
            ],
            &["assignment_id", "expected_attempt_id", "gate", "status", "reason"],
        ),
    )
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
                JsonSchema::string(Some("Required outcome for this criterion.".to_string())),
            ),
        ],
        &["id", "text", "evidence_policy"],
    );
    function_spec(
        AMEND_AGENT_TASK_TOOL,
        "Create the one allowed correction attempt for an initial sealed scoped write \
         after its review gate records changes_requested. A typed correction adds to the original \
         contract; it cannot revise an original criterion or its evidence policy. This updates \
         the durable binding but does not notify or start the worker. Use followup_task to request \
         the correction; the worker must recover its current attempt and effective contract before acting.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "reason",
                    JsonSchema::string(Some("Why a correction attempt is required.".to_string())),
                ),
                (
                    "objective",
                    JsonSchema::string(Some(
                        "Additional objective detail; the original objective still applies to a typed correction.".to_string(),
                    )),
                ),
                (
                    "acceptance_criteria",
                    JsonSchema::array(
                        criterion,
                        Some(
                            "Additional acceptance criteria for a typed correction; original IDs retain their original text and evidence policy."
                                .to_string(),
                        ),
                    ),
                ),
                (
                    "stop_condition",
                    JsonSchema::string(Some(
                        "Additional stop-condition detail; the original stop condition still applies to a typed correction.".to_string(),
                    )),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

pub(super) fn waive_agent_gate_spec() -> ToolSpec {
    function_spec(
        WAIVE_AGENT_GATE_TOOL,
        "Waive a pending soft review or verification gate with an explicit reason. \
         Other gate kinds cannot be waived.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "gate",
                    enum_schema(["review", "verification"], "Pending soft gate to waive."),
                ),
                (
                    "reason",
                    JsonSchema::string(Some("Why the gate is safe to waive.".to_string())),
                ),
            ],
            &["assignment_id", "gate", "reason"],
        ),
    )
}

pub(super) fn abandon_agent_task_spec() -> ToolSpec {
    function_spec(
        ABANDON_AGENT_TASK_TOOL,
        "Seal the assignment's current active attempt as abandoned and release its \
         task lease. When settling redundant work, supply expected_attempt_id to avoid abandoning a replacement attempt. \
         This releases occupancy only. No evidence is accepted and no original requirement or delegation coverage is resolved.",
        object_schema(
            [
                ("assignment_id", assignment_id_schema()),
                (
                    "expected_attempt_id",
                    JsonSchema::string(Some("Optional exact attempt ID the caller intends to abandon; a changed attempt is refused without abandonment.".to_string())),
                ),
                (
                    "reason",
                    JsonSchema::string(Some("Why the active task is being abandoned.".to_string())),
                ),
            ],
            &["assignment_id", "reason"],
        ),
    )
}

pub(super) fn function_spec(name: &str, description: &str, parameters: JsonSchema) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: name.to_string(),
        description: description.to_string(),
        strict: false,
        defer_loading: None,
        parameters,
        output_schema: None,
    })
}

pub(super) fn assignment_id_schema() -> JsonSchema {
    JsonSchema::string(Some(
        "UUIDv7 assignment identifier returned by agent_control/spawn.".to_string(),
    ))
}

pub(super) fn string_array_schema(description: &str) -> JsonSchema {
    JsonSchema::array(JsonSchema::string(None), Some(description.to_string()))
}

fn enum_schema<const N: usize>(values: [&str; N], description: &str) -> JsonSchema {
    JsonSchema::string_enum(
        values
            .into_iter()
            .map(|value| JsonValue::String(value.to_string()))
            .collect(),
        Some(description.to_string()),
    )
}

pub(super) fn object_schema<const N: usize>(
    properties: [(&str, JsonSchema); N],
    required: &[&str],
) -> JsonSchema {
    JsonSchema::object(
        properties
            .into_iter()
            .map(|(name, schema)| (name.to_string(), schema))
            .collect(),
        Some(required.iter().map(|name| (*name).to_string()).collect()),
        Some(false.into()),
    )
}
