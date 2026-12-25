use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::pending::{Kind, NextOperation, Owner};
use codex_protocol::validation::ValidationTerminalStatus;
use serde_json::Value;
use serde_json::json;

// Supersession is an output-only state, never a valid checklist or disposition input.
fn with_superseded(statuses: &[impl serde::Serialize]) -> Vec<Value> {
    statuses.iter().map(|status| json!(status)).chain([json!("superseded")]).collect()
}

pub(super) fn update_plan_output_schema() -> Value {
    // Compile each result variant separately to bound macro recursion without changing the schema.
    let changed = json!({
        "type":"array","description":"New or status-changed [step ID,status] pairs for current rows.",
        "items":{"type":"array","minItems":2,"maxItems":2,"prefixItems":[
            {"type":"string"},{"enum":StepStatus::ALL}
        ]}
    });
    let unresolved = json!({"type":"array","items":{"type":"string"},
        "description":"Same IDs as obligations.unresolved. Only an explicit empty list reports no open ledger entries."});
    let obligations = json!({"type":"object","description":"Derived from the existing requirement owner. Inventory IDs need explicit dispositions or authorized supersession; checklist requirements retain their completion and resolve rules.","properties":{
        "completed":{"type":"integer","minimum":0},
        "superseded":{"type":"integer","minimum":0},
        "unresolved":{"type":"array","items":{"type":"string"}},
        "items":unresolved
    },"required":["completed","superseded","unresolved","items"],"additionalProperties":false});
    let pending = json!({
        "type":"object",
        "description":"When no checklist step remains unfinished, open obligations by exact ID. For resolve-only use revision as expected_revision. For inventory.dispositions use the qualified key. No entry authorizes automatic closure.",
        "additionalProperties":{"type":"object","properties":{
            "kind":{"enum":Kind::ALL},
            "owner":{"enum":Owner::ALL},
            "source":{"type":["object","string","null"],"description":"Input reference, external inventory ID, or null if unavailable."},
            "requirement":{"type":"string"},
            "required_evidence":{"type":"string"},
            "next_operation":{"enum":NextOperation::ALL},
            "followup":{"type":"object","description":"Original sender binding and observed attempt state. report_gap leaves coverage unresolved; it is not a settlement or a request to relaunch."},
            "native_followup":{"const":true,"description":"Only the original native follow-up can settle this row. Do not submit a closing disposition."},
            "validation_argv":{"type":"array","items":{"type":"string"}},
            "worker_evidence":{"type":"object"},
            "disposition":{"type":"object"}
        },"required":["kind","owner","source","required_evidence","next_operation"],"additionalProperties":false}
    });
    let pin_state = json!({"enum":with_superseded(StepStatus::ALL)});
    let resolve_skipped = json!({"type":"object","description":"Delegation rows named in resolve; not settled by it. The rest of the update was applied.","properties":{
        "ids":{"type":"array","items":{"type":"string"}},"reason":{"type":"string"}
    },"required":["ids","reason"],"additionalProperties":false});
    let status_output = json!({
        "type":"object","properties":{
            "resolve_skipped":resolve_skipped,
            "candidate_review":{"type":"object","description":"Root self-report and host-observed revision coverage. Not independent proof."},
            "receipt":{"const":"status_v1"},"changed":changed,"unresolved":unresolved,
            "obligations":obligations,"pending":pending,
            "pinned_requirements":{"type":"object","description":"Current pin states by ID. Text and source are in display receipts. Use unresolved for open obligations.","additionalProperties":{
                "type":"object","properties":{"state":pin_state},"required":["state"],"additionalProperties":false
            }},
            "effect":{"enum":["status_only","no_op","already_satisfied"]},
            "revision":{"type":"string"},"completion_authority":{"const":"checklist_only"}
        },"required":["receipt","changed","unresolved","obligations","pinned_requirements","effect","revision","completion_authority"],
        "additionalProperties":false
    });
    let mut disposition_statuses = with_superseded(InventoryStatus::ALL);
    disposition_statuses.extend([json!(ValidationTerminalStatus::Succeeded), json!(StepStatus::Completed)]);
    let display_output = json!({
            "type":"object",
            "oneOf":[
                {"properties":{"receipt":{"const":"summary_v1"}},"not":{"required":["step_revisions"]}},
                {"properties":{"receipt":{"const":"full_v1"}},"required":["receipt","step_revisions"]}
            ],
            "properties":{
                "candidate_review":{"type":"object","description":"Root self-report and host-observed revision coverage. Not independent proof."},
                "receipt":{"enum":["summary_v1","full_v1"],"description":"summary_v1 indicates unrelated direct inventory rows were omitted. full_v1 includes all display rows and per-step CAS revisions. Standard output without filtering has no receipt tag unless full_v1 was requested."},
                "current_plan":{"type":"object","properties":{
                    "explanation":{"type":["string","null"]},
                    "plan":{"type":"array","items":{"type":"object","properties":{
                        "step":{"type":"string"},
                        "status":{"enum":StepStatus::ALL}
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
                        "state":pin_state,
                        "source":{"type":"object","properties":{
                            "input_id":{"type":"string"},"sha256":{"type":"string"}
                        },"required":["input_id","sha256"],"additionalProperties":false}
                    },"required":["text","state","source"],"additionalProperties":false
                }},
                "inventory":{"type":"object","description":"Registered rows keyed by exact inventory ID. \
                    A summary_v1 result includes only requested rows here, but unresolved entries still appear in obligations as inventory:<id>. \
                    Ordinary evidence is reported; a successful command covers only the exact check and delegation settlement covers dispatch only. \
                    Neither establishes behavioral verification or acceptance.","additionalProperties":{
                    "type":"object","properties":{
                        "requirement":{"type":"string"},
                        "native_followup":{"const":true,"description":"Only the original native follow-up can settle this row. Do not submit a closing disposition."},
                        "validation_argv":{"type":"array","items":{"type":"string"}},
                        "worker_evidence":{"type":"object"},
                        "disposition":{"type":"object","properties":{
                            "status":{"enum":disposition_statuses},
                            "evidence_scope":{"type":"string","description":"Upper bound on this historical claim: check_only, source_acquisition, delivery_only, not_launched or report_only. Not a guarantee of current freshness."},
                            "evidence":{"type":"string"},
                            "validation_receipt_id":{"type":"string"},
                            "worker_proof":{"type":"object","description":"Native receipt identity and source fingerprint as independently observed when this disposition was published. Not a guarantee of future freshness."},
                            "source":{"type":"object","properties":{"input_id":{"type":"string"},"sha256":{"type":"string"}},"required":["input_id","sha256"],"additionalProperties":false}
                        },"required":["status","evidence"],"additionalProperties":false}
                    },"required":["requirement"],"additionalProperties":false
                }},
                "changed":changed,"unresolved":unresolved,"obligations":obligations,"pending":pending,
                "resolve_skipped":resolve_skipped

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
    json!({"oneOf":[status_output, display_output, blocked_output]})
}
