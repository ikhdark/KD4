//! Owns the result schema of update_plan.
use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::WITHDRAWN;
use codex_protocol::plan_tool::pending::{Kind, NextOperation, Owner};
use serde_json::Value;
use serde_json::json;

const PLAN_RECEIPT_CURRENT_PLAN_DESCRIPTION: &str =
    "The whole checklist, for scripts: text(result) leaves it out.";
const PLAN_RECEIPT_CHANGED_DESCRIPTION: &str =
    "New or status-changed [step ID,status] pairs for current rows.";
const PLAN_RECEIPT_UNRESOLVED_DESCRIPTION: &str =
    "IDs of what is still open. Empty when the plan is closed. An inventory:<id> closes through inventory.dispositions, every other ID with its steps.";
const PLAN_RECEIPT_REMAINING_OPERATIONS_DESCRIPTION: &str = concat!(
    "What closes an open requirement that no step shows by its own text: plan.continues on a new step, ",
    "or resolve once unfinished_descendants are completed.",
);
const PLAN_RECEIPT_PENDING_DESCRIPTION: &str =
    "Once all steps are completed: what is still open, by ID, with the operation and evidence that close it.";
const PLAN_RECEIPT_SOURCE_DESCRIPTION: &str =
    "Input reference, external inventory ID, or null if unavailable.";
const PROPOSAL_SOURCE: &str =
    "Previous answer and user input references, starting line and one-based position in the source group. Not an authorization or proof of work.";
const PLAN_RECEIPT_FOLLOWUP_DESCRIPTION: &str =
    "Original sender binding and observed attempt state. report_gap leaves coverage unresolved; it is not a settlement or a request to relaunch.";
const PLAN_RECEIPT_NATIVE_FOLLOWUP_DESCRIPTION: &str =
    "Only the original native follow-up can settle this row. Do not submit a closing disposition.";
const PLAN_RECEIPT_RESOLVE_SKIPPED_DESCRIPTION: &str =
    "Delegation rows named in resolve; not settled by it. The rest of the update was applied.";
const PLAN_RECEIPT_STEP_STATES_DESCRIPTION: &str = concat!(
    "Once steps have sub-steps, needs or a block: what each open row can do, by index. ready can go on now, blocked has a reason, ",
    "waiting needs the rows in for, and sub_steps lists the parts of a row.",
);
const PLAN_RECEIPT_PREVIOUS_ANSWER_DESCRIPTION: &str =
    "Items of your previous answer that this plan does not track one by one, with the text that names each group in inventory.proposal.item.";
const PLAN_RECEIPT_LATER_MESSAGES_DESCRIPTION: &str =
    "Once all steps are completed: what the user sent while the plan was open, shortened.";
const PLAN_RECEIPT_VERIFICATION_GAP_DESCRIPTION: &str =
    "Runtime evidence that is still missing.";
const PLAN_RECEIPT_REMAINING_REQUIREMENTS_DESCRIPTION: &str =
    "Text of open requirements that no step shows by its own text, by ID.";
const PLAN_RECEIPT_INVENTORY_DESCRIPTION: &str =
    "All registered rows by inventory ID; text(result) shows the open ones after a change to the plan's structure.";
const PLAN_RECEIPT_EVIDENCE_SCOPE_DESCRIPTION: &str =
    "What the row establishes at most: delivery_only, not_launched or report_only. None of them verifies the work.";

pub(super) fn update_plan_output_schema() -> Value {
    // Separate values bound the macro recursion without changing the schema.
    let changed = json!({
        "type":"array","description":PLAN_RECEIPT_CHANGED_DESCRIPTION,
        "items":{"type":"array","minItems":2,"maxItems":2,"prefixItems":[
            {"type":"string"},{"enum":StepStatus::ALL}
        ]}
    });
    let ids = || json!({"type":"array","items":{"type":"string"}});
    let obligations = json!({"type":"object","properties":{
        "completed":{"type":"integer","minimum":0},
        "withdrawn":{"type":"integer","minimum":0},
        "unresolved":ids(),
        "remaining_operations":{"type":"object","description":PLAN_RECEIPT_REMAINING_OPERATIONS_DESCRIPTION,
            "additionalProperties":{"type":"object","properties":{
                "next_operation":{"enum":[NextOperation::Resolve,NextOperation::PlanContinues,NextOperation::RecoverHistory]},
                "unfinished_descendants":{"type":"integer","minimum":0}
            },"required":["next_operation","unfinished_descendants"],"additionalProperties":false}}
    },"required":["completed","withdrawn","unresolved"],"additionalProperties":false});
    let proposal = json!({"type":"object","description":PROPOSAL_SOURCE});
    let finding = json!({"type":"object","properties":{
        "assignment_id":{"type":"string"}, "attempt_id":{"type":"string"},
        "criterion_id":{"type":"string"}, "quote":{"type":"string"}
    },"required":["assignment_id","attempt_id","criterion_id","quote"],"additionalProperties":false});
    let pending = json!({
        "type":"object",
        "description":PLAN_RECEIPT_PENDING_DESCRIPTION,
        "additionalProperties":{"type":"object","properties":{
            "kind":{"enum":Kind::ALL},
            "owner":{"enum":Owner::ALL},
            "source":{"type":["object","string","null"],"description":PLAN_RECEIPT_SOURCE_DESCRIPTION},
            "requirement":{"type":"string"},
            "required_evidence":{"type":"string"},
            "next_operation":{"enum":NextOperation::ALL},
            "followup":{"type":"object","description":PLAN_RECEIPT_FOLLOWUP_DESCRIPTION},
            "owner_recovery":{"type":"object"},
            "proposal":proposal,
            "finding":finding,
            "native_followup":{"const":true,"description":PLAN_RECEIPT_NATIVE_FOLLOWUP_DESCRIPTION},
            "disposition":{"type":"object"}
        },"required":["kind","owner","source","required_evidence","next_operation"],"additionalProperties":false}
    });
    let disposition_statuses = InventoryStatus::ALL.iter().map(|status| json!(status))
        .chain([json!(WITHDRAWN), json!(StepStatus::Completed)])
        .collect::<Vec<_>>();
    let inventory = json!({
        "type":"object","description":PLAN_RECEIPT_INVENTORY_DESCRIPTION,
        "additionalProperties":{"type":"object","properties":{
            "requirement":{"type":"string"},
            "proposal":proposal,
            "finding":finding,
            "native_followup":{"const":true,"description":PLAN_RECEIPT_NATIVE_FOLLOWUP_DESCRIPTION},
            "disposition":{"type":"object","properties":{
                "status":{"enum":disposition_statuses},
                "evidence_scope":{"type":"string","description":PLAN_RECEIPT_EVIDENCE_SCOPE_DESCRIPTION},
                "evidence":{"type":"string"},
                "source":{"type":"object","properties":{"input_id":{"type":"string"},"sha256":{"type":"string"}},"required":["input_id","sha256"],"additionalProperties":false}
            },"required":["status","evidence"],"additionalProperties":false}
        },"required":["requirement"],"additionalProperties":false}
    });
    let indexes = || json!({"type":"array","items":{"type":"integer","minimum":0}});
    let step_states = json!({"type":"object","description":PLAN_RECEIPT_STEP_STATES_DESCRIPTION,"properties":{
        "ready":indexes(),
        "blocked":{"type":"array","items":{"type":"object","properties":{
            "index":{"type":"integer","minimum":0},"reason":{"type":"string"}
        },"required":["index","reason"],"additionalProperties":false}},
        "waiting":{"type":"array","items":{"type":"object","properties":{
            "index":{"type":"integer","minimum":0},"for":indexes()
        },"required":["index","for"],"additionalProperties":false}},
        "sub_steps":{"type":"array","items":{"type":"object","properties":{
            "index":{"type":"integer","minimum":0},"steps":indexes()
        },"required":["index","steps"],"additionalProperties":false}}
    },"required":["ready"],"additionalProperties":false});
    let previous_answer = json!({"type":"object","description":PLAN_RECEIPT_PREVIOUS_ANSWER_DESCRIPTION,"properties":{
        "items":{"type":"integer","minimum":0},
        "groups":{"type":"array","items":{"type":"object","properties":{
            "items":{"type":"integer","minimum":0},"item":{"type":"string"}
        },"required":["items","item"],"additionalProperties":false}},
        "next":{"type":"string"}
    },"required":["items","groups","next"],"additionalProperties":false});
    let later_messages = json!({"type":"object","description":PLAN_RECEIPT_LATER_MESSAGES_DESCRIPTION,"properties":{
        "texts":ids(),"older_omitted":{"type":"integer","minimum":0},"next":{"type":"string"}
    },"required":["texts","older_omitted","next"],"additionalProperties":false});
    json!({
        "type":"object",
        "properties":{
            "effect":{"enum":PlanUpdateEffect::ALL},
            "revision":{"type":"string"},
            "current_plan":{"type":"object","description":PLAN_RECEIPT_CURRENT_PLAN_DESCRIPTION,"properties":{
                "explanation":{"type":["string","null"]},
                "plan":{"type":"array","items":{"type":"object","properties":{
                    "step":{"type":"string"},
                    "status":{"enum":StepStatus::ALL}
                },"required":["step","status"],"additionalProperties":false}}
            },"required":["explanation","plan"],"additionalProperties":false},
            "step_ids":ids(),
            "changed":changed,
            "unresolved":{"type":"array","items":{"type":"string"},"description":PLAN_RECEIPT_UNRESOLVED_DESCRIPTION},
            "obligations":obligations,
            "remaining_requirements":{"type":"object","description":PLAN_RECEIPT_REMAINING_REQUIREMENTS_DESCRIPTION,"additionalProperties":{"type":"string"}},
            "inventory":inventory,
            "pending":pending,
            "resolve_skipped":{"type":"object","description":PLAN_RECEIPT_RESOLVE_SKIPPED_DESCRIPTION,"properties":{
                "ids":ids(),"reason":{"type":"string"}
            },"required":["ids","reason"],"additionalProperties":false},
            "step_states":step_states,
            "previous_answer":previous_answer,
            "later_messages":later_messages,
            "verification_gap":{"type":"string","description":PLAN_RECEIPT_VERIFICATION_GAP_DESCRIPTION}
        },
        "required":["effect","revision","current_plan","step_ids","changed","unresolved","obligations"],
        "additionalProperties":false
    })
}
