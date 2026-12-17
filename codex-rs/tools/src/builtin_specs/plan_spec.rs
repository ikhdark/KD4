use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::validation::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

pub fn create_update_plan_tool() -> ToolSpec {
    let status = || JsonSchema::string_enum(
        vec![json!("pending"), json!("in_progress"), json!("completed")], None,
    );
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
        ("step".into(), nonblank_text("Nonblank task step text.")),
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
    let array = || JsonSchema::array(JsonSchema::default(), None);
    let nonempty_array = || JsonSchema { min_items: Some(1), ..array() };
    let empty_array = || JsonSchema { max_items: Some(0), ..array() };
    let optional_null = |key: &str| {
        JsonSchema::object(BTreeMap::from([(key.into(), JsonSchema::null(None))]), None, None)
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
    }, Some("Update statuses without replacing other rows. Provide exactly one non-null index or step_id per entry. The resulting checklist may have at most one in_progress step.".into()));
    updates.min_items = Some(1);
    let reference = JsonSchema::object(BTreeMap::from([
        ("input_id".into(), JsonSchema::string(None)),
        ("sha256".into(), JsonSchema::string(None)),
    ]), Some(vec!["input_id".into(), "sha256".into()]), Some(false.into()));
    let pins = JsonSchema::array(JsonSchema::object(BTreeMap::from([
        ("text".into(), nonblank_text("Original nonblank requirement text; preserved independently of checklist rows.")),
        ("source".into(), reference.clone().allow_null()),
    ]), Some(vec!["text".into()]), Some(false.into())), Some(
        "Add requirements without replacing any checklist or outstanding scope. Source defaults to the latest accepted user text; explicit input_id/sha256 must authenticate against accepted input. Repeating the same text/source preserves its stable ID and state.".into()));
    let evidence_object = || JsonSchema::object(BTreeMap::new(), None, Some(true.into()));
    let dependency_sha = || JsonSchema {
        pattern: Some(r"^[0-9a-f]{64}$".into()),
        ..JsonSchema::string(Some("Lowercase SHA-256.".into()))
    };
    let necessity_evidence = JsonSchema {
        min_items: Some(1),
        ..bounded_array(bounded_text("Evidence reference (nonblank, up to 256 bytes).", 256), None, 16)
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
            ("id".into(), JsonSchema::string(Some("Retained native generation-N or tool executionId.".into()))),
            ("evidenceRef".into(), bounded_text("Evidence reference (nonblank, up to 256 bytes).", 256)),
            ("repeatOf".into(), JsonSchema::string(Some("A distinct retained native node; requires both identities.".into()))),
            ("workIdentity".into(), dependency_sha()),
            ("inputIdentity".into(), dependency_sha()),
            ("necessity".into(), JsonSchema::string_enum(vec![json!("required"), json!("unnecessary"), json!("unknown")], None)),
            ("necessityEvidence".into(), JsonSchema {
                description: Some("1–16 evidence references required for required or unnecessary assessments.".into()),
                ..JsonSchema::default()
            }),
        ]), Some(vec!["id".into(), "evidenceRef".into()]), Some(false.into()))
    };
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
    let validation_argv = JsonSchema {
        min_items: Some(1),
        ..JsonSchema::array(JsonSchema::string(None), Some("Exact argv required by the criterion; the first entry must be a nonblank executable. Use an absolute source path for a different working directory. Only verified with a matching native input-bound receipt closes this criterion; blocked and unverified leave it open.".into()))
    };
    let inventory_id = || JsonSchema {
        min_length: Some(1),
        max_length: Some(128),
        pattern: Some(r"^[^\u0000-\u0020\u007F-\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000\[\]]+$".into()),
        ..JsonSchema::string(Some("Exact case-sensitive inventory ID (1–128 UTF-8 bytes, enforced by the plan store, no whitespace, controls or brackets).".into()))
    };
    let inventory_statuses = ["verified", "no_defect", "not_applicable", "blocked", "unverified"];
    let worker_evidence = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), bounded_text("Exact nonblank criterion ID (up to 2048 bytes).", 2048)),
        ("requirement".into(), JsonSchema {
            pattern: Some(r"^inspect:[\s\S]+".into()),
            max_length: Some(2048),
            ..JsonSchema::string(Some("Exact inspect:path required by a current source-inspection criterion.".into()))
        }),
    ]), Some(vec!["assignment_id".into(), "criterion_id".into(), "requirement".into()]), Some(false.into()));
    let worker_proof = JsonSchema::object(BTreeMap::from([
        ("assignment_id".into(), JsonSchema::string(None)),
        ("attempt_id".into(), JsonSchema::string(None)),
        ("criterion_id".into(), JsonSchema::string(None)),
    ]), Some(vec!["assignment_id".into(), "attempt_id".into(), "criterion_id".into()]), Some(false.into()));
    let inventory = JsonSchema {
        description: Some("Register exact required IDs from an established inventory (new external IDs cannot start with inventory: or host-delegation-), or record evidence-backed dispositions for individual IDs. Blocked, unverified and not_applicable remain unresolved; neither checklist completion nor a reclassification can remove an inventory obligation. Ordinary rows use the evidence or rationale from the completed work without a native receipt; a no_defect result requires actual completed examination of that in-scope item. Rows explicitly bound to validation_argv or worker_evidence close only as verified with the matching proof.".into()),
        any_of: Some(vec![
            required_value("required", nonempty_array()),
            required_value("dispositions", nonempty_array()),
        ]),
        ..JsonSchema::object(BTreeMap::from([
            ("required".into(), JsonSchema::array(JsonSchema {
                // Both absent or null is valid; both populated is not.
                any_of: Some(vec![optional_null("validation_argv"), optional_null("worker_evidence")]),
                ..JsonSchema::object(BTreeMap::from([
                    ("id".into(), inventory_id()),
                    ("requirement".into(), bounded_text("Required outcome for this ID (nonblank, up to 2048 bytes).", 2048)),
                    ("validation_argv".into(), validation_argv.allow_null()),
                    ("worker_evidence".into(), JsonSchema {
                        description: Some("Root only: opt in to exact sealed proof for this assignment and criterion. Cannot be combined with validation_argv.".into()),
                        ..worker_evidence
                    }.allow_null()),
                ]), Some(vec!["id".into(), "requirement".into()]), Some(false.into()))
            }, Some("Add required IDs without dropping earlier ones. Re-registering identical entries is allowed.".into()))),
            ("dispositions".into(), JsonSchema::array(JsonSchema {
                // Proof-backed dispositions must be verified and cite exactly
                // one kind of proof. The store checks which proof a row requires.
                any_of: Some(vec![
                    JsonSchema::object(BTreeMap::from([
                        ("validation_receipt_id".into(), JsonSchema::null(None)),
                        ("worker_proof".into(), JsonSchema::null(None)),
                    ]), None, None),
                    JsonSchema {
                        any_of: Some(vec![optional_null("validation_receipt_id"), optional_null("worker_proof")]),
                        ..required_value("status", JsonSchema::string_enum(vec![json!("verified")], None))
                    },
                ]),
                ..JsonSchema::object(BTreeMap::from([
                    ("id".into(), inventory_id()),
                    ("status".into(), JsonSchema::string_enum(inventory_statuses.iter().map(|status| json!(status)).collect(), None)),
                    ("evidence".into(), bounded_text("Evidence reference or concrete rationale (nonblank, up to 2048 bytes).", 2048)),
                    ("validation_receipt_id".into(), JsonSchema::string(Some("For a verified validation_argv criterion, cite this thread's validation_receipt_id from an eligible successful exec, returned with exact drained output at launch or on ordinary final collection of the original handle. Live, status-only, event-filter, control and reuse results do not prove completion. Cite at most eight receipts per inventory update. The harness rechecks the source, binary and workload; copied text cannot substitute.".into())).allow_null()),
                    ("worker_proof".into(), JsonSchema {
                        description: Some("For a predeclared worker_evidence row marked verified, identify the current completed attempt and criterion. Requires the exact current expected_revision. Cite at most eight worker proofs per inventory update; all must validate before publication. Prose cannot substitute.".into()),
                        ..worker_proof
                    }.allow_null()),
                ]), Some(vec!["id".into(), "status".into(), "evidence".into()]), Some(false.into()))
            }, Some("Record at most one disposition per registered ID. Use at least one required entry or disposition per call. The native owner settles typed follow-up coverage; a queue acknowledgment or another attempt's receipt cannot close it.".into()))),
        ]), None, Some(false.into()))
    };
    let properties = BTreeMap::from([
        ("receipt".into(), JsonSchema::string_enum(vec![json!("status_v1"), json!("full_v1"), json!("checked_status_v1")], Some("checked_status_v1 is a final checked delivery attestation from set_plan_status; it requests reconciliation of a sole exact current-input anchor when closing a simple checklist. Otherwise equivalent to status_v1. For routine status updates where only changed statuses and unresolved IDs are needed, request status_v1. Effects other than status-only, no-op, and already-satisfied return the standard view. Use full_v1 for tagged full display state, including per-step CAS revisions. Omission preserves the standard Code Mode view; omitted receipt on direct set and inventory calls may omit unrelated inventory rows.".into()))),
        ("measurements".into(), JsonSchema::object(BTreeMap::from([
            ("requests".into(), bounded_array(annotations, Some(
                "Optional evidence-backed rework/necessity/time annotations for at most 128 retained requests (32 KiB packet). rework requires revision evidence; any unnecessary label requires necessityEvidenceRef. Totals require complete classification. Does not complete requirements or authorize work.".into()), 128)),
            ("recovery".into(), JsonSchema::object(BTreeMap::from([
                ("events".into(), bounded_array(JsonSchema::object(
                    BTreeMap::from([("event_id".into(), nonblank_text("Retained native recovery event ID."))]),
                    Some(vec!["event_id".into()]),
                    Some(true.into()),
                ), None, 128)),
            ]), None, Some(true.into()))),
            ("dependencyNodes".into(), bounded_array(dependency_node, Some(
                "Evidence-backed annotations for at most 128 retained graph nodes. These explicit assessments are not inferred savings or authority to complete work; they do not supply missing causal edges, clocks or descendant coverage.".into()), 128)),
        ]), None, Some(false.into()))),
        ("plan".into(), JsonSchema::array(item,
            Some("Replace the checklist. Use distinct step text and mark at most one row in_progress. Rows may be renamed or removed, but unfinished original obligations must be retained via continues or retired only by a structured, target-bound request_user_input choice. A narrower implementation or verification subset is not a smaller authorized scope.".into())).allow_null()),
        ("set".into(), updates.allow_null()),
        ("pin".into(), pins),
        ("inventory".into(), inventory.allow_null()),
        ("explanation".into(), JsonSchema::string(None).allow_null()),
        ("expected_revision".into(), JsonSchema::string(Some(
            "Use the full returned revision for resolve, worker proof, scope retirement and blocker reporting. For ordinary changes after sampling supply the current revision or, for set by stable IDs, matching expected_step_revisions. Stale writes are rejected without mutation. An exact closure already durably satisfied in this turn may return already_satisfied; do not retry a stale write.".into())).allow_null()),
        ("expected_step_revisions".into(), JsonSchema {
            description: Some("With set and stable step IDs, map each updated step ID to its observed revision from a full_v1 receipt to reject stale changes without replacing the checklist.".into()),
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
            Some("Retire unfinished removed step IDs or exact unresolved orphan/inventory obligation IDs. Requires the exact current expected_revision, a plan replacement without resolve, and the latest structured approval for exactly these IDs from request_user_input scope_reduction. Model prose and old receipts cannot authorize retirement.".into()))),
        ("scope_change_instructions".into(), JsonSchema {
            description: Some("Historical compatibility field. Do not supply: free-form text, even authentic user-message text, cannot authorize retirement. Use request_user_input scope_reduction instead.".into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema::string(None).into()))
        }),
        ("scope_change_refs".into(), JsonSchema {
            description: Some("Map every exact superseded ID to the same scope_reduction_approval input_id/sha256 returned by request_user_input. It applies only to the displayed revision and complete target set. A generic input-provenance reference is not approval.".into()),
            ..JsonSchema::object(BTreeMap::new(), None, Some(reference.clone().into()))
        }),
        ("scope_change_reviewed_revision".into(), JsonSchema::string(Some(
            "For a pin citing earlier accepted input, reconcile later user instructions and supply the input revision returned on reconciliation. This cannot refresh stale scope-reduction approval.".into())).allow_null()),
        ("resolve".into(), JsonSchema::array(JsonSchema::string(None), Some(
            "Explicitly complete original or pinned requirement IDs; every mapped descendant must be completed. Resolve against stored rows without retransmitting them by supplying a nonempty resolve array and the exact current expected_revision. Not validation receipts; summary/checklist rewrites alone never complete pins.".into()))),
    ]);
    // report_blocked is dispatched before the checklist decoder and admits no
    // checklist fields, even null ones. The checklist decoder counts populated
    // Option fields and a nonempty pin, not mere key presence.
    let blocked = JsonSchema::object(
        BTreeMap::from([
            ("report_blocked".into(), JsonSchema::object(BTreeMap::from([
                ("obligation_ids".into(), JsonSchema {
                    min_items: Some(1),
                    ..JsonSchema::array(JsonSchema::string(None), Some(
                        "Every unresolved ID must be listed and name the same exact prerequisite. Complete independently ready work first. Only an interactive root turn can open the question; it never resolves these IDs.".into()))
                }),
                ("receipt_call_id".into(), JsonSchema::string(Some(
                    "The receipt_call_id from a current native read_file NotFound in the primary environment.".into()))),
                ("path".into(), JsonSchema::string(Some(
                    "Exact path supplied to that read and reserved to the user in the cited input: `Only the user can provide PATH; do not create or substitute it.`".into()))),
                ("source".into(), reference),
            ]), Some(vec!["obligation_ids".into(), "receipt_call_id".into(), "path".into(), "source".into()]), Some(false.into()))),
            ("expected_revision".into(), JsonSchema::string(Some("Current exact plan revision.".into()))),
        ]),
        Some(vec!["report_blocked".into(), "expected_revision".into()]),
        Some(false.into()),
    );
    let checklist = JsonSchema {
        all_of: Some(vec![
            // An invalid inventory must not hide the inventory/resolve conflict.
            JsonSchema::any_of(vec![
                optional_null("inventory"),
                JsonSchema::object(BTreeMap::from([("resolve".into(), empty_array())]), None, None),
            ], None),
            // The store accepts nonempty scope-change fields only with plan.
            JsonSchema::any_of(vec![
                required_value("plan", array()),
                JsonSchema::object(BTreeMap::from([
                    ("superseded".into(), empty_array()),
                    ("scope_change_instructions".into(), JsonSchema::object(BTreeMap::new(), None, Some(false.into()))),
                    ("scope_change_refs".into(), JsonSchema::object(BTreeMap::new(), None, Some(false.into()))),
                ]), None, None),
            ], None),
        ]),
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
                ("expected_revision".into(), nonblank_text("Exact current plan revision.")),
                ("expected_step_revisions".into(), JsonSchema::null(None)),
                ("explanation".into(), JsonSchema::null(None)),
            ]), Some(vec!["resolve".into(), "expected_revision".into()]), None),
        ]),
        ..JsonSchema::object(properties, None, Some(false.into()))
    };
    // Compile each result variant separately to bound macro recursion without changing the schema.
    let changed = json!({
        "type":"array","description":"New or status-changed [step ID,status] pairs for current rows.",
        "items":{"type":"array","minItems":2,"maxItems":2,"prefixItems":[
            {"type":"string"},{"enum":["pending","in_progress","completed"]}
        ]}
    });
    let unresolved = json!({"type":"array","items":{"type":"string"},
        "description":"Same IDs as obligations.unresolved. Only an explicit empty list reports no open ledger entries."});
    let obligations = json!({"type":"object","description":"Derived from the existing requirement owner. Inventory IDs need explicit dispositions or authorized supersession; checklist requirements retain their completion and resolve rules.","properties":{
        "completed":{"type":"integer","minimum":0},
        "superseded":{"type":"integer","minimum":0},
        "unresolved":{"type":"array","items":{"type":"string"}}
    },"required":["completed","superseded","unresolved"],"additionalProperties":false});
    let pending = json!({
        "type":"object",
        "description":"When no checklist step remains unfinished, open obligations by exact ID. For resolve-only use revision as expected_revision. For inventory.dispositions use the qualified key. No entry authorizes automatic closure.",
        "additionalProperties":{"type":"object","properties":{
            "kind":{"enum":["pin","approved_plan","checklist","inventory","delegation","lineage"]},
            "owner":{"enum":["agent","parent","native_followup","plan_store"]},
            "source":{"type":["object","string","null"],"description":"Input reference, external inventory ID, or null if unavailable."},
            "requirement":{"type":"string"},
            "required_evidence":{"type":"string"},
            "next_operation":{"enum":["resolve","plan.continues","inventory.dispositions","await_owner","recover_history"]},
            "validation_argv":{"type":"array","items":{"type":"string"}},
            "worker_evidence":{"type":"object"},
            "disposition":{"type":"object"}
        },"required":["kind","owner","source","required_evidence","next_operation"],"additionalProperties":false}
    });
    let status_output = json!({
        "type":"object","properties":{
            "receipt":{"const":"status_v1"},"changed":changed,"unresolved":unresolved,
            "obligations":obligations,"pending":pending,
            "effect":{"enum":["status_only","no_op","already_satisfied"]},
            "revision":{"type":"string"},"completion_authority":{"const":"checklist_only"}
        },"required":["receipt","changed","unresolved","obligations","effect","revision","completion_authority"],
        "additionalProperties":false
    });
    let display_output = json!({
            "type":"object",
            "oneOf":[
                {"properties":{"receipt":{"const":"summary_v1"}},"not":{"required":["step_revisions"]}},
                {"properties":{"receipt":{"const":"full_v1"}},"required":["receipt","step_revisions"]}
            ],
            "properties":{
                "receipt":{"enum":["summary_v1","full_v1"],"description":"summary_v1 indicates unrelated direct inventory rows were omitted. full_v1 includes all display rows and per-step CAS revisions. Standard output without filtering has no receipt tag unless full_v1 was requested."},
                "current_plan":{"type":"object","properties":{
                    "explanation":{"type":["string","null"]},
                    "plan":{"type":"array","items":{"type":"object","properties":{
                        "step":{"type":"string"},
                        "status":{"enum":["pending","in_progress","completed"]}
                    },"required":["step","status"],"additionalProperties":false}}
                },"required":["explanation","plan"],"additionalProperties":false},
                "revision":{"type":"string"},
                "step_ids":{"type":"array","items":{"type":"string"}},
                "step_revisions":{"type":"object","description":"full_v1 only: observed revision of each current step, keyed by its stable step ID for expected_step_revisions.","additionalProperties":{"type":"integer","minimum":0,"maximum":u64::MAX}},
                "message":{"type":"string"},
                "effect":{"enum":["initial","structural_revision","status_only","no_op","already_satisfied"]},
                "no_progress":{"type":"boolean"},
                "completion_authority":{"const":"checklist_only"},
                "lineage_complete":{"const":false,"description":"Display results omit durable requirement lineage and are not complete replay snapshots."},
                "remaining_requirements":{"type":"object","description":"Unfinished requirement text not already carried by display rows or pinned_requirements, keyed by requirement ID; continues/superseded require returned step_ids or unresolved orphan IDs, not mapped requirement IDs. For inventory scope reduction, use the exact inventory:-qualified obligation ID from the obligation summary.","additionalProperties":{"type":"string"}},
                "pinned_requirements":{"type":"object","additionalProperties":{
                    "type":"object","properties":{
                        "text":{"type":"string"},
                        "state":{"enum":["pending","in_progress","completed","superseded"]},
                        "source":{"type":"object","properties":{
                            "input_id":{"type":"string"},"sha256":{"type":"string"}
                        },"required":["input_id","sha256"],"additionalProperties":false}
                    },"required":["text","state","source"],"additionalProperties":false
                }},
                "inventory":{"type":"object","description":"Registered rows keyed by exact inventory ID. A summary_v1 result includes only requested rows here, but unresolved entries still appear in obligations as inventory:<id>. Ordinary evidence is reported; explicit native validation evidence is checked at disposition.","additionalProperties":{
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
                "changed":changed,"unresolved":unresolved,"obligations":obligations,"pending":pending

            },
            "required":["current_plan","revision","step_ids","message","effect","no_progress","completion_authority","lineage_complete","pinned_requirements","obligations","changed","unresolved"],
            "additionalProperties":false
        });
    let blocked_output = json!({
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
        });
    ToolSpec::Function(ResponsesApiTool {
        name: "update_plan".into(),
        description: "Update a progress checklist or pin task requirements through its existing owner. For edits choose one of plan (replace), set (status changes), inventory, or nonempty pin. Combine final status changes with resolve and the current expected_revision. If stored rows need no changes, send only nonempty resolve and the exact current expected_revision. Keep inventory separate from resolve. To report a blocker, send report_blocked with expected_revision only. At most one checklist step may be in_progress. Pins survive compaction with stable IDs, authentic input provenance and explicit states; they do not discard other requirements. Checklist statuses are model reports, not proof of task correctness. report_blocked requires expected_revision and exact native evidence; it leaves debt unresolved.".into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![checklist, blocked]),
            ..JsonSchema::object(BTreeMap::new(), None, None)
        },
        output_schema: Some(json!({"oneOf":[status_output, display_output, blocked_output]}).into()),
    })
}
