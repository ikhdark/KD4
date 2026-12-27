//! Owns the update_plan receipt in each requested format.

use std::collections::BTreeSet;
use std::sync::Arc;

use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde_json::Value as JsonValue;

use crate::plan_store::PlanToolResponse;
use crate::plan_store::PlanUpdateEffect;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;

#[derive(Default)]
pub(super) struct DirectInventorySelection {
    required: BTreeSet<String>,
    dispositions: BTreeSet<String>,
}

impl DirectInventorySelection {
    pub(super) fn from_request(inventory: &serde_json::Map<String, JsonValue>) -> Self {
        let ids = |key: &str| {
            inventory
                .get(key)
                .and_then(JsonValue::as_array)
                .into_iter()
                .flatten()
                .filter_map(|row| row.get("id").and_then(JsonValue::as_str))
                .map(str::to_owned)
                .collect()
        };
        Self {
            required: ids("required"),
            dispositions: ids("dispositions"),
        }
    }
}

pub(super) const STATUS_RECEIPT: &str = "status_v1";

pub(super) const FULL_RECEIPT: &str = "full_v1";

pub(super) enum PlanReceipt {
    Standard,
    Status { checked: bool },
    Full,
}

pub struct PlanToolOutput {
    pub(super) receipt: PlanReceipt,
    pub(super) changed: Vec<(String, StepStatus)>,
    pub(super) direct_inventory_summary: Option<DirectInventorySelection>,
    pub(super) current_plan: UpdatePlanArgs,
    pub(super) effect: PlanUpdateEffect,
    pub(super) revision: String,
    pub(super) lineage: Arc<crate::plan_store::PlanLineage>,
    /// Delegation rows the request named in `resolve`; the rest of it was applied.
    pub(super) resolve_skipped: Vec<String>,
    pub(super) delegations: crate::plan_store::PlanDelegationObservations,
    pub(super) verification_gap: Option<String>,
    /// The gap still keeps a tool-owned answer from being delivered.
    pub(super) gap_holds_answer: bool,
}

const PLAN_UPDATED_MESSAGE: &str = "Plan updated";

const PLAN_UNCHANGED_MESSAGE: &str = "Plan unchanged";

impl PlanToolOutput {
    pub(super) fn all_steps_completed(&self) -> bool {
        self.current_plan.plan.iter().all(|step| step.status == StepStatus::Completed)
    }

    fn response_result(&self, direct_inventory_summary: Option<&DirectInventorySelection>) -> JsonValue {
        // Project both lookup paths from the same owner, even on a compact
        // request that falls back to a structural display result.
        let status_v1 = matches!(self.receipt, PlanReceipt::Status { .. })
            && (self.effect == PlanUpdateEffect::StatusOnly || self.effect.is_no_progress());
        let (mut response, obligations) = if status_v1 {
            let response = serde_json::json!({
                "receipt": STATUS_RECEIPT, "effect": self.effect.as_str(),
                "revision": self.revision,
                "pinned_requirements": self.lineage.pinned_requirement_states(),
                "completion_authority": crate::plan_store::checklist_completion_authority(),
            });
            (response, self.lineage.obligation_summary(&self.current_plan))
        } else {
            let view = self.response_view();
            (self.display_result(&view, direct_inventory_summary), view.obligations)
        };
        response["changed"] = serde_json::json!(self.changed);
        response["unresolved"] = serde_json::json!(obligations.unresolved);
        if !self.resolve_skipped.is_empty() {
            response["resolve_skipped"] = serde_json::json!({
                "ids": self.resolve_skipped,
                "reason": crate::plan_store::DELEGATION_ROWS_NOT_RESOLVED,
            });
        }
        if let Some(gap) = &self.verification_gap {
            response["verification_gap"] = gap.as_str().into();
        }
        if status_v1 {
            response["obligations"] = serde_json::json!(obligations);
        }
        if response["obligations"].is_object() {
            response["obligations"]["items"] = serde_json::json!(obligations.unresolved);
        }
        if !obligations.unresolved.is_empty() && self.all_steps_completed() {
            response["pending"] = serde_json::json!(
                self.lineage.pending_with_delegations(&obligations.unresolved, &self.delegations)
            );
            if !status_v1 {
                let remaining = self.lineage.remaining_requirements(&self.current_plan);
                if !remaining.is_empty() {
                    response["remaining_requirements"] = serde_json::json!(remaining);
                }
            }
        } else if !obligations.unresolved.is_empty() {
            let remaining = self.lineage.remaining_requirement_view(&self.current_plan);
            if !remaining.operations.is_empty() {
                response["obligations"]["remaining_operations"] = serde_json::json!(remaining.operations);
                if !status_v1 {
                    response["remaining_requirements"] = serde_json::json!(remaining.text);
                }
            }
        }
        response
    }

    fn display_result(
        &self,
        view: &PlanToolResponse,
        direct_inventory_summary: Option<&DirectInventorySelection>,
    ) -> JsonValue {
        let step_revisions = matches!(self.receipt, PlanReceipt::Full).then(|| {
            view.step_ids
                .iter()
                .map(|id| (id, self.lineage.step_revision(id)))
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        let mut response = serde_json::json!(view);
        if let Some(fields) = response.as_object_mut() {
            // This is a display projection, not a full replay authority.
            if let Some(step_revisions) = step_revisions {
                fields.insert("receipt".into(), serde_json::json!(FULL_RECEIPT));
                fields.insert("step_revisions".into(), serde_json::json!(step_revisions));
            }
            fields.insert("pinned_requirements".into(), serde_json::json!(self.lineage.pinned_requirements()));
            let (inventory, omitted) = match direct_inventory_summary {
                Some(requested) => self
                    .lineage
                    .direct_inventory(&requested.required, &requested.dispositions),
                None => (self.lineage.inventory(), false),
            };
            if omitted {
                fields.insert("receipt".into(), serde_json::json!("summary_v1"));
            }
            if !inventory.is_empty() {
                fields.insert("inventory".into(), serde_json::json!(inventory));
            }
        }
        response
    }

    fn response_view(&self) -> PlanToolResponse {
        PlanToolResponse {
            obligations: self.lineage.obligation_summary(&self.current_plan),
            completion_authority: crate::plan_store::checklist_completion_authority(),
            lineage: crate::plan_store::PlanLineage::default(),
            lineage_complete: false,
            revision: self.revision.clone(),
            step_ids: self
                .current_plan
                .plan
                .iter()
                .map(|item| self.lineage.step_id(&item.step))
                .collect(),
            message: self.message().to_string(),
            effect: self.effect.as_str().to_string(),
            no_progress: self.effect.is_no_progress(),
            current_plan: self.current_plan.clone(),
        }
    }

    pub(super) fn message(&self) -> &'static str {
        match self.effect {
            PlanUpdateEffect::NoOp => PLAN_UNCHANGED_MESSAGE,
            PlanUpdateEffect::AlreadySatisfied => "Plan update already satisfied",
            PlanUpdateEffect::Initial
            | PlanUpdateEffect::StructuralRevision
            | PlanUpdateEffect::StatusOnly
            | PlanUpdateEffect::ExplanationOnly => PLAN_UPDATED_MESSAGE,
        }
    }
}

impl ToolOutput for PlanToolOutput {
    fn log_preview(&self) -> String {
        self.message().to_string()
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn sampling_request_signal(&self) -> Option<JsonValue> {
        // Preserve the tool-outcome bookkeeping signal without prompting for
        // checklist reconciliation.
        Some(serde_json::json!({
            "kind": "plan_update",
            "plan": self.current_plan,
            "effect": self.effect.as_str(),
            "revision": self.revision,
            "no_progress": self.effect.is_no_progress(),
            "verification_gap": self.gap_holds_answer,
        }))
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut output = FunctionCallOutputPayload::from_text(
            self.response_result(self.direct_inventory_summary.as_ref())
                .to_string(),
        );
        output.success = Some(true);

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.response_result(None)
    }
}
