use codex_protocol::plan_tool::pending::{Kind, NextOperation, Owner};
use serde_json::Value;
use serde_json::json;

pub(super) fn update_plan_output_schema() -> Value {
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
    json!({"oneOf":[status_output, display_output, blocked_output]})
}
