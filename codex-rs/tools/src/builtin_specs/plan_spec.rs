//! Owns the role-specific update_plan contract and plan input schemas.

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::validation::CHECK_EXECUTION_REFUSAL;
use codex_protocol::validation::ValidationTerminalStatus;
use codex_protocol::validation::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

mod receipts;

const PLAN_STEP_DESCRIPTION: &str = "Nonblank task step text.";
const PLAN_CONTINUES_DESCRIPTION: &str = concat!(
    "Use exact IDs from the previous result's step_ids or durable lineage, not invented labels such as step-1. ",
    "These carry forward unfinished requirements, including splits/merges; a single one-to-one continuation preserves identity. ",
    "For remaining requirements use only those routed to plan.continues, never an already mapped ID.",
);
const PLAN_STEP_ID_DESCRIPTION: &str =
    "Full stable step ID or unique prefix of at least eight characters.";
const PLAN_UPDATES_DESCRIPTION: &str =
    "Update statuses without replacing other rows. Provide exactly one non-null index or step_id per entry. The resulting checklist may have at most one in_progress step.";
const PLAN_PIN_TEXT_DESCRIPTION: &str =
    "Original nonblank requirement text; preserved independently of checklist rows.";
const PLAN_PINS_DESCRIPTION: &str = concat!(
    "Add requirements without replacing any checklist or outstanding scope. ",
    "Source defaults to the latest accepted user text. An explicit pin[].source must authenticate the accepted input with {input_id, sha256}. For earlier input see scope_change_reviewed_revision. ",
    "Repeating the same text/source preserves its stable ID and state.",
);
const PLAN_EVIDENCE_REFERENCE_DESCRIPTION: &str = "Evidence reference (nonblank, up to 256 bytes).";
const PLAN_NODE_ID_DESCRIPTION: &str = "Retained native generation-N or tool executionId.";
const PLAN_REPEAT_OF_DESCRIPTION: &str =
    "A distinct retained native node; requires both identities.";
const PLAN_NECESSITY_EVIDENCE_DESCRIPTION: &str =
    "1–16 evidence references required for required or unnecessary assessments.";
const PLAN_SAMPLING_REQUEST_ID_DESCRIPTION: &str =
    "Retained request ID, current for this generation, or next for the next distinct logical request in this turn. No inferred labels.";
const PLAN_IMPLEMENTED_AT_MS_DESCRIPTION: &str =
    "Native turn-clock implementation milestone, no later than this request dispatch.";
const PLAN_EVIDENCE_REF_DESCRIPTION: &str =
    "Reference establishing revision of implemented work, not temporal order alone.";
const PLAN_UNNECESSARY_DESCRIPTION: &str =
    "Explicit necessity assessment, not inferred from retries/repetition.";
const PLAN_MODEL_TIME_ATTRIBUTION_DESCRIPTION: &str =
    "Optional attribution fields. If present, requestSpan must be an object or null.";
const PLAN_INVENTORY_ID_DESCRIPTION: &str =
    "Exact case-sensitive inventory ID (1–128 UTF-8 bytes, enforced by the plan store, no whitespace, controls or brackets).";
const PLAN_CRITERION_ID_DESCRIPTION: &str = "Exact nonblank criterion ID (up to 2048 bytes).";
const PLAN_REQUIREMENT_DESCRIPTION: &str =
    "Exact inspect:path required by a current source-inspection criterion.";
const PLAN_INVENTORY_DESCRIPTION: &str = "Register exact required IDs from an established inventory (new external IDs cannot start with inventory: or host-delegation-), or record evidence-backed dispositions for individual IDs. \
     Blocked, unverified and not_applicable remain unresolved; neither checklist completion nor a reclassification can remove an inventory obligation. \
     Ordinary rows report completed work with evidence or rationale; no_defect requires actual examination of that item. \
     Compilation, syntax and Git checks are not behavioral verification. \
     Keep behavioral obligations separate from retained validation_argv rows; each bound row requires its own matching proof.";
const PLAN_INVENTORY_ROOT: &str =
    "Keep worker_evidence source acquisition separate from behavioral obligations too.";
const PLAN_REQUIRED_OUTCOME_DESCRIPTION: &str =
    "Required outcome for this ID (nonblank, up to 2048 bytes).";
const PLAN_WORKER_EVIDENCE_DESCRIPTION: &str =
    "Root only: predeclare a scoped_write assignment in this root and checkout. Its current source_inspection criterion must require this exact inspect:path with current freshness. Cannot be combined with validation_argv.";
const PLAN_REQUIRED_DESCRIPTION: &str =
    "Add required IDs without dropping earlier ones. Re-registering identical entries is allowed.";
const PLAN_DISPOSITION_ID_DESCRIPTION: &str =
    "External inventory ID (1–128 UTF-8 bytes) or its inventory:-qualified key.";
const PLAN_DISPOSITION_EVIDENCE_DESCRIPTION: &str =
    "Evidence reference or concrete rationale (nonblank, up to 2048 bytes).";
const PLAN_VALIDATION_ARGV_DESCRIPTION: &str =
    "Only for re-registering an unchanged existing native check row; use its exact retained argv. \
     For settlement use status succeeded with a matching retained native input-bound receipt. \
     This closes only the named check, never a behavioral requirement.";
const PLAN_VALIDATION_RECEIPT_ID_DESCRIPTION: &str = "For an existing validation_argv row use status succeeded and cite this thread's retained validation_receipt_id from an eligible successful exec with exact drained output (at launch or on ordinary final collection of the original handle). \
     Live, status-only, event-filter, control and reuse results do not prove completion. \
     Cite at most eight receipts per inventory update. \
     The harness rechecks the source, binary and workload; copied text cannot substitute.";
const PLAN_WORKER_PROOF_DESCRIPTION: &str = "For a predeclared worker_evidence row marked verified, identify the current completed attempt and criterion. \
     Requires a successful sealed receipt citing that inspection, current dependencies, no negative verdict, and the exact current expected_revision. \
     Cite at most eight worker proofs per inventory update. \
     The harness rechecks the attempt, receipt and source at settlement; acquisition alone does not prove examination or correctness.";
const PLAN_FINDING_DESCRIPTION: &str = "Open defect and evidence, or unresolved coverage.";
const PLAN_VERDICT_DESCRIPTION: &str =
    "Root only. Record the integrated candidate assessment with a plan update. Not independent acceptance. Clean requires no open findings.";
const PLAN_FINDINGS_DESCRIPTION: &str =
    "Current open findings; changes_needed requires at least one. The receipt limit is not a limit on findings: preserve every open occurrence in the inventory and cite it in evidence if details do not fit.";
const PLAN_REVIEW_EVIDENCE_DESCRIPTION: &str = "Identify the affected consumer, original failure, regression risk checked, outcome and disposition of prior findings. \
     Compilation, syntax and Git checks do not establish behavior. \
     Use insufficient_evidence for material gaps.";
const PLAN_RECEIPT_DESCRIPTION: &str = concat!(
    "By default set_plan_status selects status_v1 or its checked delivery attestation checked_status_v1 automatically. ",
    "The latter requests reconciliation only for eligible root delivery; otherwise it is equivalent to status_v1. ",
    "Both return changed statuses and unresolved IDs for status-only, no-op and already-satisfied effects; other effects return the standard view. ",
    "Use full_v1 for tagged full display state, including per-step CAS revisions. ",
    "Omission preserves the standard Code Mode view; omitted receipt on direct set and inventory calls may omit unrelated inventory rows."
);
const PLAN_REQUESTS_DESCRIPTION: &str =
    "Optional evidence-backed rework/necessity/time annotations for at most 128 retained requests (32 KiB packet). rework requires revision evidence; any unnecessary label requires necessityEvidenceRef. Totals require complete classification. Does not complete requirements or authorize work.";
const PLAN_RECOVERY_EVENT_ID_DESCRIPTION: &str = "Retained native recovery event ID.";
const PLAN_DEPENDENCY_NODES_DESCRIPTION: &str =
    "Evidence-backed annotations for at most 128 retained graph nodes. These explicit assessments are not inferred savings or authority to complete work; they do not supply missing causal edges, clocks or descendant coverage.";
const PLAN_PLAN_DESCRIPTION: &str = concat!(
    "Replace the checklist. Use distinct step text and mark at most one row in_progress. ",
    "Use continues to retain unfinished original obligations across renames or removals. ",
    "A narrower implementation or verification subset is not a smaller authorized scope."
);
const PLAN_RETIREMENT: &str =
    "Retirement requires a structured, target-bound request_user_input choice.";
const PLAN_EXPLANATION_DESCRIPTION: &str = "Checklist explanation; omit for resolve-only updates.";
const PLAN_EXPECTED_STEP_REVISIONS_DESCRIPTION: &str =
    "With set and stable step IDs, map each updated step ID to its observed revision from a full_v1 receipt to reject stale changes without replacing the checklist.";
const PLAN_SUPERSEDED_DESCRIPTION: &str =
    "Retire unfinished removed step IDs or exact unresolved orphan/inventory obligation IDs. Requires the exact current expected_revision, a plan replacement without resolve, and the latest structured approval for exactly these IDs from request_user_input scope_reduction. Model prose and old receipts cannot authorize retirement.";
const PLAN_SCOPE_CHANGE_INSTRUCTIONS_DESCRIPTION: &str =
    "Historical compatibility field. Do not supply: free-form text, even authentic user-message text, cannot authorize retirement. Use request_user_input scope_reduction instead.";
const PLAN_SCOPE_REDUCTION_APPROVAL_DESCRIPTION: &str =
    "Pass request_user_input's scope_input_provenance.scope_reduction_approval once, with the exact approved expected_revision and complete superseded ID set. A generic input-provenance reference is not approval.";
const PLAN_SCOPE_CHANGE_REFS_DESCRIPTION: &str =
    "Legacy alternative to scope_reduction_approval; omit for new calls. Legacy calls must map every exact superseded ID to the same structured approval reference. Do not combine the two fields.";
const PLAN_SCOPE_CHANGE_REVIEWED_REVISION_DESCRIPTION: &str = concat!(
    codex_code_mode_protocol::earlier_plan_pin_provenance!(),
    " This is an input revision, not the plan's expected_revision.",
);
const PLAN_OBLIGATION_IDS_DESCRIPTION: &str =
    "Every unresolved ID must be listed and name the same exact prerequisite. Complete independently ready work first. Only an interactive root turn can open the question; it never resolves these IDs.";
const PLAN_RECEIPT_CALL_ID_DESCRIPTION: &str =
    "The receipt_call_id from a current native read_file NotFound in the primary environment.";
const PLAN_BLOCKED_PATH_DESCRIPTION: &str = "Exact path supplied to the NotFound read.";
const PLAN_BLOCKED_SOURCE_DESCRIPTION: &str = concat!(
    "Use the accepted input's exact {input_id, sha256}, not the path, quotation or receipt ID. ",
    "That original requirement must reserve supply to the user and forbid creation and substitution, e.g. Only the user can provide `PATH`; do not create or substitute it.",
);
const PLAN_EXPECTED_REVISION_DESCRIPTION: &str = "Current exact plan revision.";
const PLAN_RESOLVE_REVISION_DESCRIPTION: &str = "Exact current plan revision.";
const UPDATE_PLAN_DESCRIPTION: &str = concat!(
    "Update a progress checklist or pin task requirements through its existing owner. ",
    "For edits choose one of plan (replace), set (status changes), inventory, or nonempty pin. ",
    "For explicit resolution, combine final status changes with resolve and the current expected_revision. ",
    "If stored rows need no changes, send only nonempty resolve and the exact current expected_revision. ",
    "Keep inventory separate from resolve. ",
    "To report a blocker, send report_blocked with exact native evidence and expected_revision only; it leaves debt unresolved. ",
    "At most one checklist step may be in_progress. ",
    "Pins survive compaction with stable IDs, authentic input provenance and explicit states; they do not discard other requirements. ",
    "Checklist statuses are model reports, not proof of task correctness.",
    "\n\n",
    "Closing steps in Code Mode: `await set_plan_status(prior, [[index, status], ...], resolveIds?)`, with prior the latest plan receipt, closes verified steps and resolves the listed requirement IDs in one update. ",
    "For a step handoff only, `await advance_plan_step(prior,completedIndex,nextIndex)` completes one step and starts the next in one revision-checked update; keep the returned receipt. ",
    "obligations is a summary object, not an array; iterate the unresolved IDs. ",
    codex_code_mode_protocol::empty_delivery_retry!(),
);

const ROOT_PLAN_DELIVERY: &str = codex_code_mode_protocol::checked_plan_delivery!();
const WORKER_PLAN_DELIVERY: &str =
    "Pass the explicit verified IDs that are ready for resolution. Pass [] when none are ready; inspect unresolved.";

const EXPECTED_REVISION: &str = concat!(
    "Use the full returned revision for resolve and blocker reporting. ",
    "Take it from the latest update receipt or retained plan context; a blocker receipt gives blocked_prerequisite.plan_revision, not the full checklist. ",
    "For ordinary changes after sampling supply the current revision or, for set by stable IDs, matching expected_step_revisions. ",
    "Stale writes are rejected without mutation. ",
    "An exact closure already durably satisfied in this turn may return already_satisfied; do not retry a stale write.",
);
const ROOT_EXPECTED_REVISION: &str =
    "Worker proofs and scope retirement also require the exact current revision.";

const DISPOSITIONS: &str = concat!(
    "Record at most one disposition per registered ID. Use at least one required entry or disposition per call. ",
    r#"When evidence establishes an ordinary inventory:<id> outcome without a bound proof, send {dispositions: [{id: "inventory:<id>", status: "verified", evidence: "<reference or concrete rationale>"}]} with the current expected_revision. Use no_defect only after examining the item and finding no defect. "#,
    "The native owner settles typed follow-up coverage; a queue acknowledgment or another attempt's receipt cannot close it.",
);

const RESOLVE: &str = concat!(
    "Explicitly complete original or pinned requirement IDs; every mapped descendant must be completed. ",
    "For remaining IDs check obligations.remaining_operations[id].next_operation (pending[id] after checklist completion). ",
    "Use resolve only for that route, with zero unfinished_descendants after the proposed update. ",
    "Resolve against stored rows without retransmitting them by supplying a nonempty resolve array and the exact current expected_revision; ",
    "the Code Mode helper set_plan_status(prior, [], verifiedIds) sends exactly that. ",
    "Not validation receipts; summary/checklist rewrites alone never complete pins.",
);

/// The same authenticated reference is returned by request_user_input.
pub(super) fn input_reference_schema() -> JsonSchema {
    JsonSchema::object(BTreeMap::from([
        ("input_id".into(), JsonSchema::string(None)),
        ("sha256".into(), JsonSchema::string(None)),
    ]), Some(vec!["input_id".into(), "sha256".into()]), Some(false.into()))
}

pub fn create_update_plan_tool() -> ToolSpec {
    create_update_plan_tool_for_role(false)
}

pub fn create_update_plan_tool_for_role(is_worker: bool) -> ToolSpec {
    let describe = |common: &str, root: &str| {
        if is_worker { common.to_owned() } else { format!("{common} {root}") }
    };
    let delivery = if is_worker { WORKER_PLAN_DELIVERY } else { ROOT_PLAN_DELIVERY };
    // Workers can cite their own validation receipts and reconcile earlier pin
    // sources. Only the root can submit a review, bind workers or obtain retirement approval.
    let fields = |mut common: BTreeMap<String, JsonSchema>, root: BTreeMap<String, JsonSchema>| {
        if !is_worker {
            common.extend(root);
        }
        common
    };
    let status = || JsonSchema::string_enum(StepStatus::ALL.iter().map(|s| json!(s)).collect(), None);
    let nonblank_text = |description: &str| JsonSchema {
        pattern: Some(nonblank_text_schema_pattern()),
        ..JsonSchema::string(Some(description.into()))
    };
    // JSON Schema measures characters. The native plan store separately
    // enforces the UTF-8 byte limits stated in the field descriptions.
    let bounded_text = |description: &str, max_length| JsonSchema {
        max_length: Some(max_length),
        ..nonblank_text(description)
    };
    let bounded_array = |items, description, max_items| JsonSchema {
        max_items: Some(max_items),
        ..JsonSchema::array(items, description)
    };
    let item = JsonSchema::object(BTreeMap::from([
        ("step".into(), nonblank_text(PLAN_STEP_DESCRIPTION)),
        ("status".into(), status()),
        ("continues".into(), JsonSchema::array(JsonSchema::string(None),
            Some(PLAN_CONTINUES_DESCRIPTION.into()))),
    ]), Some(vec!["step".into(), "status".into()]), Some(false.into()));
    let required_value = |key: &str, shape| {
        JsonSchema::object(
            BTreeMap::from([(key.into(), shape)]),
            Some(vec![key.into()]),
            None,
        )
    };
    let array = || JsonSchema::array(JsonSchema::default(), None);
    let nonempty_array = || JsonSchema { min_items: Some(1), ..array() };
    let empty_array = || JsonSchema { max_items: Some(0), ..array() };
    let optional_null = |key: &str| {
        JsonSchema::object(BTreeMap::from([(key.into(), JsonSchema::null(None))]), None, None)
    };
    let index = JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(None) };
    let step_id = JsonSchema::string(Some(PLAN_STEP_ID_DESCRIPTION.into()));
    let mut updates = JsonSchema::array(JsonSchema {
        one_of: Some(vec![
            required_value("index", index.clone()),
            required_value("step_id", JsonSchema::string(None)),
        ]),
        ..JsonSchema::object(BTreeMap::from([
            ("index".into(), index.allow_null()),
            ("step_id".into(), step_id.allow_null()),
            ("status".into(), status()),
        ]), Some(vec!["status".into()]), Some(false.into()))
    }, Some(PLAN_UPDATES_DESCRIPTION.into()));
    updates.min_items = Some(1);
    let reference = input_reference_schema();
    let pins = JsonSchema::array(JsonSchema::object(BTreeMap::from([
        ("text".into(), nonblank_text(PLAN_PIN_TEXT_DESCRIPTION)),
        ("source".into(), reference.clone().allow_null()),
    ]), Some(vec!["text".into()]), Some(false.into())), Some(
        PLAN_PINS_DESCRIPTION.into()));
    let evidence_object = || JsonSchema::object(BTreeMap::new(), None, Some(true.into()));
    let dependency_sha = || JsonSchema {
        pattern: Some(r"^[0-9a-f]{64}$".into()),
        ..JsonSchema::string(Some("Lowercase SHA-256.".into()))
    };
    let evidence_reference = || bounded_text(PLAN_EVIDENCE_REFERENCE_DESCRIPTION, 256);
    let necessity_evidence = JsonSchema {
        min_items: Some(1),
        ..bounded_array(evidence_reference(), None, 16)
    };
    let dependency_node = JsonSchema {
        all_of: Some(vec![
            JsonSchema::any_of(vec![
                optional_null("repeatOf"),
                JsonSchema::object(BTreeMap::new(), Some(vec!["workIdentity".into(), "inputIdentity".into()]), None),
            ], None),
            JsonSchema::any_of(vec![
                JsonSchema::object(BTreeMap::from([
                    ("necessity".into(), JsonSchema::string_enum(vec![json!("unknown")], None)),
                ]), None, None),
                required_value("necessityEvidence", necessity_evidence),
            ], None),
        ]),
        ..JsonSchema::object(BTreeMap::from([
            ("id".into(), JsonSchema::string(Some(PLAN_NODE_ID_DESCRIPTION.into()))),
            ("evidenceRef".into(), evidence_reference()),
            ("repeatOf".into(), JsonSchema::string(Some(PLAN_REPEAT_OF_DESCRIPTION.into()))),
            ("workIdentity".into(), dependency_sha()),
            ("inputIdentity".into(), dependency_sha()),
            ("necessity".into(), JsonSchema::string_enum(vec![json!("required"), json!("unnecessary"), json!("unknown")], None)),
            ("necessityEvidence".into(), JsonSchema {
                description: Some(PLAN_NECESSITY_EVIDENCE_DESCRIPTION.into()),
                ..JsonSchema::default()
            }),
        ]), Some(vec!["id".into(), "evidenceRef".into()]), Some(false.into()))
    };
    let annotations = JsonSchema::object(BTreeMap::from([
        ("samplingRequestId".into(), JsonSchema::string(Some(PLAN_SAMPLING_REQUEST_ID_DESCRIPTION.into()))),
        ("workKind".into(), JsonSchema::string_enum(vec![json!("implementation"), json!("rework"), json!("other")], None)),
        ("revision".into(), JsonSchema::object(BTreeMap::from([
            ("artifactSha256".into(), JsonSchema::string(None)),
            ("implementedAtMs".into(), JsonSchema::integer(Some(PLAN_IMPLEMENTED_AT_MS_DESCRIPTION.into()))),
            ("evidenceRef".into(), JsonSchema::string(Some(PLAN_EVIDENCE_REF_DESCRIPTION.into()))),
            ("cause".into(), JsonSchema::string(None)),
            ("causeEvidenceRef".into(), JsonSchema::string(None)),
            ("criticalPath".into(), evidence_object()),
        ]), Some(vec!["artifactSha256".into(), "implementedAtMs".into(), "evidenceRef".into()]), Some(false.into()))),
        ("unnecessary".into(), JsonSchema::boolean(Some(PLAN_UNNECESSARY_DESCRIPTION.into()))),
        ("necessityEvidenceRef".into(), JsonSchema::string(None)),
        ("operationId".into(), JsonSchema::string(None)),
        ("duplicateOf".into(), JsonSchema::string(None)),
        ("modelTimeAttribution".into(), JsonSchema {
            description: Some(PLAN_MODEL_TIME_ATTRIBUTION_DESCRIPTION.into()),
            ..JsonSchema::object(BTreeMap::from([
                ("requestSpan".into(), evidence_object().allow_null()),
            ]), None, Some(true.into()))
        }),
    ]), Some(vec!["samplingRequestId".into()]), Some(false.into()));
    let validation_argv = JsonSchema {
        min_items: Some(1),
        ..JsonSchema::array(JsonSchema::string(None), Some(format!("{PLAN_VALIDATION_ARGV_DESCRIPTION} {CHECK_EXECUTION_REFUSAL}")))
    };
    let inventory_id = || JsonSchema {
        min_length: Some(1),
        max_length: Some(128),
        pattern: Some(r"^[^\u0000-\u0020\u007F-\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000\[\]]+$".into()),
        ..JsonSchema::string(Some(PLAN_INVENTORY_ID_DESCRIPTION.into()))
    };
    let worker_evidence = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), bounded_text(PLAN_CRITERION_ID_DESCRIPTION, 2048)),
        ("requirement".into(), JsonSchema {
            pattern: Some(r"^inspect:[\s\S]+".into()),
            max_length: Some(2048),
            ..JsonSchema::string(Some(PLAN_REQUIREMENT_DESCRIPTION.into()))
        }),
    ]), Some(vec!["assignment_id".into(), "criterion_id".into(), "requirement".into()]), Some(false.into()));
    let worker_proof = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("attempt_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), JsonSchema::string(None)),
    ]), Some(vec!["assignment_id".into(), "attempt_id".into(), "criterion_id".into()]), Some(false.into()));
    let claims = || InventoryStatus::ALL.iter().map(|status| json!(status));
    let succeeded = json!(ValidationTerminalStatus::Succeeded);
    let inventory = JsonSchema {
        description: Some(describe(PLAN_INVENTORY_DESCRIPTION, PLAN_INVENTORY_ROOT)),
        any_of: Some(vec![
            required_value("required", nonempty_array()),
            required_value("dispositions", nonempty_array()),
        ]),
        ..JsonSchema::object(BTreeMap::from([
            ("required".into(), JsonSchema::array(JsonSchema {
                // Both absent or null is valid; both populated is not.
                any_of: (!is_worker).then(|| vec![optional_null("validation_argv"), optional_null("worker_evidence")]),
                ..JsonSchema::object(fields(BTreeMap::from([
                    ("id".into(), inventory_id()),
                    ("requirement".into(), bounded_text(PLAN_REQUIRED_OUTCOME_DESCRIPTION, 2048)),
                    ("validation_argv".into(), validation_argv.allow_null()),
                ]), BTreeMap::from([
                    ("worker_evidence".into(), JsonSchema {
                        description: Some(PLAN_WORKER_EVIDENCE_DESCRIPTION.into()),
                        ..worker_evidence
                    }.allow_null()),
                ])), Some(vec!["id".into(), "requirement".into()]), Some(false.into()))
            }, Some(PLAN_REQUIRED_DESCRIPTION.into()))),
            ("dispositions".into(), JsonSchema::array(JsonSchema {
                // Retain the original verified spelling for existing clients.
                // A command success can never substitute for a worker proof.
                any_of: Some(vec![
                    JsonSchema::object(fields(BTreeMap::from([
                        ("status".into(), JsonSchema::string_enum(claims().collect(), None)),
                        ("validation_receipt_id".into(), JsonSchema::null(None)),
                    ]), BTreeMap::from([
                        ("worker_proof".into(), JsonSchema::null(None)),
                    ])), None, None),
                    JsonSchema {
                        any_of: (!is_worker).then(|| vec![optional_null("validation_receipt_id"), optional_null("worker_proof")]),
                        ..required_value("status", JsonSchema::string_enum(vec![json!(InventoryStatus::Verified)], None))
                    },
                    JsonSchema::object(fields(BTreeMap::from([
                        ("status".into(), JsonSchema::string_enum(vec![succeeded.clone()], None)),
                        ("validation_receipt_id".into(), JsonSchema::string(None)),
                    ]), BTreeMap::from([
                        ("worker_proof".into(), JsonSchema::null(None)),
                    ])), Some(vec!["status".into(), "validation_receipt_id".into()]), None),
                ]),
                ..JsonSchema::object(fields(BTreeMap::from([
                    ("id".into(), JsonSchema {
                        max_length: Some(128 + INVENTORY_ID_PREFIX.len() as u64),
                        description: Some(PLAN_DISPOSITION_ID_DESCRIPTION.into()),
                        ..inventory_id()
                    }),
                    ("status".into(), JsonSchema::string_enum(claims().chain([succeeded]).collect(), None)),
                    ("evidence".into(), bounded_text(PLAN_DISPOSITION_EVIDENCE_DESCRIPTION, 2048)),
                    ("validation_receipt_id".into(), JsonSchema::string(Some(
                        PLAN_VALIDATION_RECEIPT_ID_DESCRIPTION.into()
                    )).allow_null()),
                ]), BTreeMap::from([
                    ("worker_proof".into(), JsonSchema {
                        description: Some(PLAN_WORKER_PROOF_DESCRIPTION.into()),
                        ..worker_proof
                    }.allow_null()),
                ])), Some(vec!["id".into(), "status".into(), "evidence".into()]), Some(false.into()))
            }, Some(DISPOSITIONS.into()))),
        ]), None, Some(false.into()))
    };
    let finding = JsonSchema::object(BTreeMap::from([
        ("path".into(), bounded_text("Affected source path.", 1024)),
        ("origin".into(), JsonSchema::string_enum(codex_protocol::plan_tool::FindingOrigin::ALL.iter().map(|v| json!(v)).collect(), None)),
        ("finding".into(), bounded_text(PLAN_FINDING_DESCRIPTION, 1024)),
    ]), Some(vec!["path".into(), "origin".into(), "finding".into()]), Some(false.into()));
    let properties = fields(BTreeMap::from([
        ("receipt".into(), JsonSchema::string_enum(vec![json!("status_v1"), json!("full_v1"), json!("checked_status_v1")], Some(PLAN_RECEIPT_DESCRIPTION.into()))),
        ("measurements".into(), JsonSchema::object(BTreeMap::from([
            ("requests".into(), bounded_array(annotations, Some(
                PLAN_REQUESTS_DESCRIPTION.into()), 128)),
            ("recovery".into(), JsonSchema::object(BTreeMap::from([
                ("events".into(), bounded_array(JsonSchema::object(
                    BTreeMap::from([("event_id".into(), nonblank_text(PLAN_RECOVERY_EVENT_ID_DESCRIPTION))]),
                    Some(vec!["event_id".into()]),
                    Some(true.into()),
                ), None, 128)),
            ]), None, Some(true.into()))),
            ("dependencyNodes".into(), bounded_array(dependency_node, Some(
                PLAN_DEPENDENCY_NODES_DESCRIPTION.into()), 128)),
        ]), None, Some(false.into()))),
        ("plan".into(), JsonSchema::array(item,
            Some(describe(PLAN_PLAN_DESCRIPTION, PLAN_RETIREMENT))).allow_null()),
        ("set".into(), updates.allow_null()),
        ("pin".into(), pins),
        ("inventory".into(), inventory.allow_null()),
        ("explanation".into(), JsonSchema::string(Some(
            PLAN_EXPLANATION_DESCRIPTION.into())).allow_null()),
        ("expected_revision".into(), JsonSchema::string(Some(describe(EXPECTED_REVISION, ROOT_EXPECTED_REVISION))).allow_null()),
        ("expected_step_revisions".into(), JsonSchema {
            description: Some(PLAN_EXPECTED_STEP_REVISIONS_DESCRIPTION.into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema {
                minimum: Some(0.into()),
                maximum: Some(u64::MAX.into()),
                ..JsonSchema::integer(None)
            }.into()))
        }.allow_null()),
        ("scope_change_reviewed_revision".into(), JsonSchema::string(Some(
            PLAN_SCOPE_CHANGE_REVIEWED_REVISION_DESCRIPTION.into())).allow_null()),
        ("resolve".into(), JsonSchema::array(JsonSchema::string(None), Some(RESOLVE.into()))),
    ]), BTreeMap::from([
        ("self_review".into(), JsonSchema::object(BTreeMap::from([
            ("verdict".into(), JsonSchema::string_enum(codex_protocol::plan_tool::ReviewVerdict::ALL.iter().map(|v| json!(v)).collect(),
                Some(PLAN_VERDICT_DESCRIPTION.into()))),
            ("findings".into(), bounded_array(finding, Some(PLAN_FINDINGS_DESCRIPTION.into()), 64)),
            ("evidence".into(), bounded_text(PLAN_REVIEW_EVIDENCE_DESCRIPTION, 2048)),
        ]), Some(vec!["verdict".into(), "evidence".into()]), Some(false.into()))),
        ("superseded".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
            ("step_id".into(), JsonSchema::string(None)),
            ("reason".into(), JsonSchema::string(None)),
        ]), Some(vec!["step_id".into(), "reason".into()]), Some(false.into())),
            Some(PLAN_SUPERSEDED_DESCRIPTION.into()))),
        ("scope_change_instructions".into(), JsonSchema {
            description: Some(PLAN_SCOPE_CHANGE_INSTRUCTIONS_DESCRIPTION.into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema::string(None).into()))
        }),
        ("scope_reduction_approval".into(), JsonSchema {
            description: Some(PLAN_SCOPE_REDUCTION_APPROVAL_DESCRIPTION.into()),
            ..reference.clone()
        }.allow_null()),
        ("scope_change_refs".into(), JsonSchema {
            description: Some(PLAN_SCOPE_CHANGE_REFS_DESCRIPTION.into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(reference.clone().into()))
        }),
    ]));
    // report_blocked is dispatched before the checklist decoder and admits no
    // checklist fields, even null ones. The checklist decoder counts populated
    // Option fields and a nonempty pin, not mere key presence.
    let blocked = JsonSchema::object(
        BTreeMap::from([
            ("report_blocked".into(), JsonSchema::object(BTreeMap::from([
                ("obligation_ids".into(), JsonSchema {
                    min_items: Some(1),
                    ..JsonSchema::array(JsonSchema::string(None), Some(
                        PLAN_OBLIGATION_IDS_DESCRIPTION.into()))
                }),
                ("receipt_call_id".into(), JsonSchema::string(Some(
                    PLAN_RECEIPT_CALL_ID_DESCRIPTION.into()))),
                ("path".into(), JsonSchema::string(Some(
                    PLAN_BLOCKED_PATH_DESCRIPTION.into()))),
                ("source".into(), JsonSchema {
                    description: Some(PLAN_BLOCKED_SOURCE_DESCRIPTION.into()),
                    ..reference
                }),
            ]), Some(vec!["obligation_ids".into(), "receipt_call_id".into(), "path".into(), "source".into()]), Some(false.into()))),
            ("expected_revision".into(), JsonSchema::string(Some(PLAN_EXPECTED_REVISION_DESCRIPTION.into()))),
        ]),
        Some(vec!["report_blocked".into(), "expected_revision".into()]),
        Some(false.into()),
    );
    // An invalid inventory must not hide the inventory/resolve conflict.
    let mut constraints = vec![JsonSchema::any_of(vec![
        optional_null("inventory"),
        JsonSchema::object(BTreeMap::from([("resolve".into(), empty_array())]), None, None),
    ], None)];
    if !is_worker {
        // The store accepts nonempty scope-change fields only with plan.
        constraints.push(JsonSchema::any_of(vec![
            required_value("plan", array()),
            JsonSchema::object(BTreeMap::from([
                ("superseded".into(), empty_array()),
                ("scope_reduction_approval".into(), JsonSchema::null(None)),
                ("scope_change_instructions".into(), JsonSchema::object(BTreeMap::new(), None, Some(false.into()))),
                ("scope_change_refs".into(), JsonSchema::object(BTreeMap::new(), None, Some(false.into()))),
            ]), None, None),
        ], None));
    }
    let checklist = JsonSchema {
        all_of: Some(constraints),
        one_of: Some(vec![
            required_value("plan", array()),
            required_value("set", array()),
            required_value("pin", nonempty_array()),
            required_value("inventory", evidence_object()),
            JsonSchema::object(BTreeMap::from([
                ("plan".into(), JsonSchema::null(None)),
                ("set".into(), JsonSchema::null(None)),
                ("pin".into(), empty_array()),
                ("inventory".into(), JsonSchema::null(None)),
                ("resolve".into(), nonempty_array()),
                ("expected_revision".into(), nonblank_text(PLAN_RESOLVE_REVISION_DESCRIPTION)),
                ("expected_step_revisions".into(), JsonSchema::null(None)),
                ("explanation".into(), JsonSchema::null(None)),
            ]), Some(vec!["resolve".into(), "expected_revision".into()]), None),
        ]),
        ..JsonSchema::object(properties, None, Some(false.into()))
    };
    ToolSpec::Function(ResponsesApiTool {
        name: "update_plan".into(),
        description: format!("{UPDATE_PLAN_DESCRIPTION} {delivery}"),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![checklist, blocked]),
            ..JsonSchema::object(BTreeMap::new(), None, None)
        },
        output_schema: Some(receipts::update_plan_output_schema().into()),
    })
}
