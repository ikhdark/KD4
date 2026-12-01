use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

pub fn create_update_plan_tool() -> ToolSpec {
    let status = || JsonSchema::string_enum(
        vec![json!("pending"), json!("in_progress"), json!("completed")], None,
    );
    let item = JsonSchema::object(BTreeMap::from([
        ("step".into(), JsonSchema::string(Some("Task step text.".into()))),
        ("status".into(), status()),
        ("continues".into(), JsonSchema::array(JsonSchema::string(None),
            Some("Use exact IDs from the previous result's step_ids or durable lineage, not invented labels such as step-1. These carry forward unfinished requirements, including splits/merges; a single one-to-one continuation preserves identity.".into()))),
    ]), Some(vec!["step".into(), "status".into()]), Some(false.into()));
    let required_value = |key: &str, shape| {
        JsonSchema::object(
            BTreeMap::from([(key.into(), shape)]),
            Some(vec![key.into()]),
            None,
        )
    };
    let index = JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(None) };
    let step_id = JsonSchema::string(Some("Full stable step ID or unique prefix of at least eight characters.".into()));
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
    }, Some("Update statuses without replacing other rows. Provide exactly one non-null index or step_id per entry.".into()));
    updates.min_items = Some(1);
    let reference = JsonSchema::object(BTreeMap::from([
        ("input_id".into(), JsonSchema::string(None)),
        ("sha256".into(), JsonSchema::string(None)),
    ]), Some(vec!["input_id".into(), "sha256".into()]), Some(false.into()));
    let pins = JsonSchema::array(JsonSchema::object(BTreeMap::from([
        ("text".into(), JsonSchema::string(Some("Original requirement text; preserved independently of checklist rows.".into()))),
        ("source".into(), reference.clone().allow_null()),
    ]), Some(vec!["text".into()]), Some(false.into())), Some(
        "Add requirements without replacing any checklist or outstanding scope. Source defaults to the latest accepted user text; explicit input_id/sha256 must authenticate against accepted input. Repeating the same text/source preserves its stable ID and state.".into()));
    let evidence_object = || JsonSchema::object(BTreeMap::new(), None, Some(true.into()));
    let annotations = JsonSchema::object(BTreeMap::from([
        ("samplingRequestId".into(), JsonSchema::string(Some("Retained request ID, current for this generation, or next for the next distinct logical request in this turn. No inferred labels.".into()))),
        ("workKind".into(), JsonSchema::string_enum(vec![json!("implementation"), json!("rework"), json!("other")], None)),
        ("revision".into(), JsonSchema::object(BTreeMap::from([
            ("artifactSha256".into(), JsonSchema::string(None)),
            ("implementedAtMs".into(), JsonSchema::integer(Some("Native turn-clock implementation milestone, no later than this request dispatch.".into()))),
            ("evidenceRef".into(), JsonSchema::string(Some("Reference establishing revision of implemented work, not temporal order alone.".into()))),
            ("cause".into(), JsonSchema::string(None)),
            ("causeEvidenceRef".into(), JsonSchema::string(None)),
            ("criticalPath".into(), evidence_object()),
        ]), Some(vec!["artifactSha256".into(), "implementedAtMs".into(), "evidenceRef".into()]), Some(false.into()))),
        ("unnecessary".into(), JsonSchema::boolean(Some("Explicit necessity assessment, not inferred from retries/repetition.".into()))),
        ("necessityEvidenceRef".into(), JsonSchema::string(None)),
        ("operationId".into(), JsonSchema::string(None)),
        ("duplicateOf".into(), JsonSchema::string(None)),
        ("modelTimeAttribution".into(), JsonSchema {
            description: Some("Optional attribution fields. If present, requestSpan must be an object or null.".into()),
            ..JsonSchema::object(BTreeMap::from([
                ("requestSpan".into(), evidence_object().allow_null()),
            ]), None, Some(true.into()))
        }),
    ]), Some(vec!["samplingRequestId".into()]), Some(false.into()));
    let validation_argv = JsonSchema::array(JsonSchema::string(None), Some("Exact argv required by the criterion; use an absolute source path for a different working directory. Only verified with a matching native input-bound receipt closes this criterion; blocked and unverified leave it open.".into()));
    let inventory_id = || JsonSchema::string(Some("Exact case-sensitive inventory ID (1–128 bytes, no whitespace, controls or brackets).".into()));
    let inventory_statuses = ["verified", "no_defect", "not_applicable", "blocked", "unverified"];
    let worker_evidence = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), JsonSchema::string(None)),
        ("requirement".into(), JsonSchema::string(Some("Exact inspect:path required by a current source-inspection criterion.".into()))),
    ]), Some(vec!["assignment_id".into(), "criterion_id".into(), "requirement".into()]), Some(false.into()));
    let worker_proof = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("attempt_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), JsonSchema::string(None)),
    ]), Some(vec!["assignment_id".into(), "attempt_id".into(), "criterion_id".into()]), Some(false.into()));
    let inventory = JsonSchema {
        description: Some("Register exact required IDs from an established inventory or record evidence-backed dispositions for individual IDs. Blocks and unverified dispositions remain unresolved; checklist edits and resolve cannot close inventory IDs.".into()),
        ..JsonSchema::object(BTreeMap::from([
            ("required".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
                ("id".into(), inventory_id()),
                ("requirement".into(), JsonSchema::string(Some("Required outcome for this ID (nonblank, up to 2048 bytes).".into()))),
                ("validation_argv".into(), validation_argv.allow_null()),
                ("worker_evidence".into(), JsonSchema {
                    description: Some("Root only: opt in to exact sealed proof for this assignment and criterion. Cannot be combined with validation_argv.".into()),
                    ..worker_evidence
                }.allow_null()),
            ]), Some(vec!["id".into(), "requirement".into()]), Some(false.into())), Some("Add required IDs without dropping earlier ones. Re-registering identical entries is allowed.".into()))),
            ("dispositions".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
                ("id".into(), inventory_id()),
                ("status".into(), JsonSchema::string_enum(inventory_statuses.iter().map(|status| json!(status)).collect(), None)),
                ("evidence".into(), JsonSchema::string(Some("Evidence reference or concrete rationale (nonblank, up to 2048 bytes).".into()))),
                ("validation_receipt_id".into(), JsonSchema::string(Some("For a validation_argv criterion marked verified, cite validation_receipt_id from an eligible exec owned by this thread whose launch returned exact closed output without a live handle. A poll or reuse receipt does not supply this ID. Cite at most eight receipts per inventory update. The harness rechecks the source, binary and workload; copied text cannot substitute.".into())).allow_null()),
                ("worker_proof".into(), JsonSchema {
                    description: Some("For a predeclared worker_evidence row marked verified, identify the current completed attempt and criterion. Requires the exact current expected_revision. At most one per call; prose cannot substitute.".into()),
                    ..worker_proof
                }.allow_null()),
            ]), Some(vec!["id".into(), "status".into(), "evidence".into()]), Some(false.into())), Some("Record at most one disposition per registered ID. Use at least one required entry or disposition per call.".into()))),
        ]), None, Some(false.into()))
    };
    let properties = BTreeMap::from([
        ("receipt".into(), JsonSchema::string_enum(vec![json!("status_v1")], Some("Opt in to compact status-only receipts; other effects and omitted receipt retain the full projection.".into()))),
        ("measurements".into(), JsonSchema::object(BTreeMap::from([
            ("requests".into(), JsonSchema::array(annotations, Some(
                "Optional evidence-backed rework/necessity/time annotations for at most 128 retained requests. Totals require complete classification. Does not complete requirements or authorize work.".into()))),
            ("recovery".into(), evidence_object()),
            ("dependencyNodes".into(), JsonSchema::array(evidence_object(), Some(
                "At most 128 referenced annotations for retained native graph node IDs (generation-N or tool executionId). Fields: id, evidenceRef, repeatOf, workIdentity/inputIdentity (SHA256), necessity (required/unnecessary/unknown), necessityEvidence (1..16 refs). These are explicit assessments, not inferred savings or authority to complete work; they do not supply missing causal edges, clocks or descendant coverage.".into()))),
        ]), None, Some(false.into()))),
        ("plan".into(), JsonSchema::array(item,
            Some("Replace the checklist. Rows may be renamed or removed, but unfinished requirements must be retained via continues or retired with accepted user authorization.".into())).allow_null()),
        ("set".into(), updates.allow_null()),
        ("pin".into(), pins),
        ("inventory".into(), inventory.allow_null()),
        ("explanation".into(), JsonSchema::string(None).allow_null()),
        ("expected_revision".into(), JsonSchema::string(Some(
            "Revision returned by the last update, required after the plan changed since this sampling step. Rejects stale writes without mutation. An exact closure already durably satisfied in this turn may return already_satisfied; do not retry a stale write.".into())).allow_null()),
        ("expected_step_revisions".into(), JsonSchema {
            description: Some("With set and stable step IDs, map each updated step ID to its observed revision to reject stale changes without replacing the checklist.".into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema {
                minimum: Some(0.into()),
                maximum: Some(u64::MAX.into()),
                ..JsonSchema::integer(None)
            }.into()))
        }.allow_null()),
        ("superseded".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
            ("step_id".into(), JsonSchema::string(None)),
            ("reason".into(), JsonSchema::string(None)),
        ]), Some(vec!["step_id".into(), "reason".into()]), Some(false.into())),
            Some("User-authorized retirement of unfinished removed step/orphan IDs; requires plan (not pin/set) and an authentic input citation.".into()))),
        ("scope_change_instructions".into(), JsonSchema {
            description: Some("With plan, map superseded IDs to exact accepted user text authorizing the scope change; explanation alone is not authorization.".into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema::string(None).into()))
        }),
        ("scope_change_refs".into(), JsonSchema {
            description: Some("With plan, map superseded IDs to authentic input_id/sha256 references returned on reconciliation, instead of exact text.".into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(reference.clone().into()))
        }),
        ("scope_change_reviewed_revision".into(), JsonSchema::string(Some(
            "When citing earlier input, reconcile all later user instructions and supply the input revision returned on reconciliation.".into())).allow_null()),
        ("resolve".into(), JsonSchema::array(JsonSchema::string(None), Some(
            "Explicitly complete original or pinned requirement IDs; every mapped descendant must be completed. For an unmapped pin, submit the unchanged plan plus resolve. Not validation receipts; summary/checklist rewrites alone never complete pins.".into()))),
    ]);
    // report_blocked is dispatched before the checklist decoder and admits no
    // checklist fields, even null ones. The checklist decoder counts populated
    // Option fields and a nonempty pin, not mere key presence.
    let blocked = JsonSchema::object(
        BTreeMap::from([
            ("report_blocked".into(), JsonSchema::object(BTreeMap::from([
                ("obligation_ids".into(), JsonSchema::array(JsonSchema::string(None), Some(
                    "Exact still-unresolved requirement IDs. Complete independently ready work first; the report never resolves these IDs.".into()))),
                ("receipt_call_id".into(), JsonSchema::string(Some(
                    "The receipt_call_id from a current native read_file NotFound in the primary environment.".into()))),
                ("path".into(), JsonSchema::string(Some(
                    "Exact path supplied to that read and reserved to the user in the cited input: `Only the user can provide PATH; do not create or substitute it.`".into()))),
                ("source".into(), reference.clone()),
            ]), Some(vec!["obligation_ids".into(), "receipt_call_id".into(), "path".into(), "source".into()]), Some(false.into()))),
            ("expected_revision".into(), JsonSchema::string(Some("Current exact plan revision.".into()))),
        ]),
        Some(vec!["report_blocked".into(), "expected_revision".into()]),
        Some(false.into()),
    );
    let array = || JsonSchema::array(JsonSchema::default(), None);
    let checklist = JsonSchema {
        one_of: Some(vec![
            required_value("plan", array()),
            required_value("set", array()),
            required_value("pin", JsonSchema { min_items: Some(1), ..array() }),
            required_value("inventory", evidence_object()),
        ]),
        ..JsonSchema::object(properties, None, Some(false.into()))
    };
    ToolSpec::Function(ResponsesApiTool {
        name: "update_plan".into(),
        description: "Update a progress checklist or pin task requirements through its existing owner. Unavailable in Plan mode. Use exactly one non-null plan, set, inventory, or nonempty pin; alternatively, send report_blocked with expected_revision only. At most one checklist step may be in_progress. Pins survive compaction with stable IDs, authentic input provenance and explicit states; they do not discard other requirements. Checklist statuses are model reports, not proof of task correctness. report_blocked requires expected_revision and exact native evidence; it leaves debt unresolved.".into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![checklist, blocked]),
            ..JsonSchema::object(BTreeMap::new(), None, None)
        },
        output_schema: Some(json!({"oneOf":[{"type":"object","properties":{"receipt":{"const":"status_v1"},"changed":{"type":"array","description":"Changed [step ID,status] pairs.","items":{"type":"array","minItems":2,"maxItems":2,"prefixItems":[{"type":"string"},{"enum":["pending","in_progress","completed"]}]}},"unresolved":{"type":"array","items":{"type":"string"}},"effect":{"const":"status_only"},"revision":{"type":"string"},"completion_authority":{"const":"checklist_only"}},"required":["receipt","changed","unresolved","effect","revision","completion_authority"],"additionalProperties":false},{
            "type":"object",
            "properties":{
                "current_plan":{"type":"object","properties":{
                    "explanation":{"type":["string","null"]},
                    "plan":{"type":"array","items":{"type":"object","properties":{
                        "step":{"type":"string"},
                        "status":{"enum":["pending","in_progress","completed"]}
                    },"required":["step","status"],"additionalProperties":false}}
                },"required":["explanation","plan"],"additionalProperties":false},
                "revision":{"type":"string"},
                "step_ids":{"type":"array","items":{"type":"string"}},
                "message":{"type":"string"},
                "effect":{"enum":["initial","structural_revision","status_only","no_op","already_satisfied"]},
                "no_progress":{"type":"boolean"},
                "completion_authority":{"const":"checklist_only"},
                "lineage_complete":{"const":false,"description":"This compact model result omits durable requirement lineage and is not a complete replay snapshot."},
                "remaining_requirements":{"type":"object","description":"Unfinished requirement text not already carried by display rows or pinned_requirements, keyed by requirement ID; continues/superseded require returned step_ids or unresolved orphan IDs, not mapped requirement IDs.","additionalProperties":{"type":"string"}},
                "pinned_requirements":{"type":"object","additionalProperties":{
                    "type":"object","properties":{
                        "text":{"type":"string"},
                        "state":{"enum":["pending","in_progress","completed","superseded"]},
                        "source":{"type":"object","properties":{
                            "input_id":{"type":"string"},"sha256":{"type":"string"}
                        },"required":["input_id","sha256"],"additionalProperties":false}
                    },"required":["text","state","source"],"additionalProperties":false
                }},
                "inventory":{"type":"object","description":"Registered rows keyed by exact inventory ID. Unresolved entries appear in obligations as inventory:<id>. Ordinary evidence is reported; explicit native validation evidence is checked at disposition.","additionalProperties":{
                    "type":"object","properties":{
                        "requirement":{"type":"string"},
                        "validation_argv":{"type":"array","items":{"type":"string"}},
                        "worker_evidence":{"type":"object"},
                        "disposition":{"type":"object","properties":{
                            "status":{"enum":["verified","no_defect","not_applicable","blocked","unverified","superseded"]},
                            "evidence":{"type":"string"},
                            "validation_receipt_id":{"type":"string"},
                            "worker_proof":{"type":"object","description":"Native receipt identity and source fingerprint as independently observed when this disposition was published. Not a guarantee of future freshness."},
                            "source":{"type":"object","properties":{"input_id":{"type":"string"},"sha256":{"type":"string"}},"required":["input_id","sha256"],"additionalProperties":false}
                        },"required":["status","evidence"],"additionalProperties":false}
                    },"required":["requirement"],"additionalProperties":false
                }},
                "obligations":{"type":"object","description":"Derived from the existing requirement owner. Inventory IDs need explicit dispositions or authorized supersession; checklist requirements retain their completion and resolve rules.","properties":{
                    "completed":{"type":"integer","minimum":0},
                    "superseded":{"type":"integer","minimum":0},
                    "unresolved":{"type":"array","items":{"type":"string"}}
                },"required":["completed","superseded","unresolved"],"additionalProperties":false},

            },
            "required":["current_plan","revision","step_ids","message","effect","no_progress","completion_authority","lineage_complete","pinned_requirements","obligations"],
            "additionalProperties":false
        },{
            "type":"object",
            "properties":{
                "request_state":{"const":"incomplete"},
                "blocked_prerequisite":{
                    "type":"object",
                    "properties":{
                        "receipt_call_id":{"type":"string"},
                        "path":{"type":"string"},
                        "canonical_uri":{"type":"string"},
                        "environment_id":{"type":"string"},
                        "obligation_ids":{"type":"array","items":{"type":"string"}},
                        "plan_revision":{"type":"string"}
                    },
                    "required":["receipt_call_id","path","canonical_uri","environment_id","obligation_ids","plan_revision"],
                    "additionalProperties":false
                }
            },
            "required":["request_state","blocked_prerequisite"],
            "additionalProperties":false
        }]}).into()),
    })
}
