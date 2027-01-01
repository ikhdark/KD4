//! Owns the update_plan result: the object a script gets, and its printed form for a direct call.

use std::sync::Arc;

use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_tools::ToolName;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;

const COVER_LATER_MESSAGES: &str = concat!(
    "The user sent these while the plan was open, oldest first. Completed steps do not show that each was dealt with. ",
    "Before you answer, do what is still missing, or say in the answer what is not done.",
);

pub struct PlanToolOutput {
    pub(super) changed: Vec<(String, StepStatus)>,
    pub(super) current_plan: UpdatePlanArgs,
    pub(super) effect: PlanUpdateEffect,
    pub(super) revision: String,
    pub(super) lineage: Arc<crate::plan_store::PlanLineage>,
    /// Delegation rows the request named in `resolve`; the rest of it was applied.
    pub(super) resolve_skipped: Vec<String>,
    pub(super) delegations: crate::plan_store::PlanDelegationObservations,
    /// Items of the previous answer that the new plan does not track.
    pub(super) previous_answer: Option<JsonValue>,
    pub(super) later_messages: Option<crate::plan_store::LaterMessages>,
    pub(super) verification_gap: Option<String>,
    /// The gap still keeps a tool-owned answer from being delivered.
    pub(super) gap_holds_answer: bool,
}

impl PlanToolOutput {
    pub(super) fn all_steps_completed(&self) -> bool {
        self.current_plan.plan.iter().all(|step| step.status == StepStatus::Completed)
    }

    fn result(&self) -> JsonValue {
        let obligations = self.lineage.obligation_summary(&self.current_plan);
        let remaining = self.lineage.remaining_requirement_view(&self.current_plan);
        let mut result = serde_json::json!({
            "effect": self.effect,
            "revision": self.revision,
            "current_plan": self.current_plan,
            "step_ids": self.current_plan.plan.iter()
                .map(|item| self.lineage.step_id(&item.step)).collect::<Vec<_>>(),
            "changed": self.changed,
            "unresolved": obligations.unresolved,
            "obligations": obligations,
        });
        if let Some(states) = self.lineage.step_states(&self.current_plan) {
            result["step_states"] = serde_json::json!(states);
        }
        if let Some(items) = &self.previous_answer {
            result["previous_answer"] = items.clone();
        }
        if let Some(messages) = &self.later_messages {
            result["later_messages"] = serde_json::json!({
                "texts": messages.texts, "older_omitted": messages.omitted, "next": COVER_LATER_MESSAGES,
            });
        }
        let inventory = self.lineage.inventory();
        if !inventory.is_empty() {
            result["inventory"] = serde_json::json!(inventory);
        }
        if !remaining.text.is_empty() {
            result["remaining_requirements"] = serde_json::json!(remaining.text);
        }
        if !obligations.unresolved.is_empty() {
            if self.all_steps_completed() {
                result["pending"] = serde_json::json!(
                    self.lineage.pending_with_delegations(&obligations.unresolved, &self.delegations)
                );
            } else if !remaining.operations.is_empty() {
                result["obligations"]["remaining_operations"] = serde_json::json!(remaining.operations);
            }
        }
        if !self.resolve_skipped.is_empty() {
            result["resolve_skipped"] = serde_json::json!({
                "ids": self.resolve_skipped,
                "reason": crate::plan_store::DELEGATION_ROWS_NOT_RESOLVED,
            });
        }
        if let Some(gap) = &self.verification_gap {
            result["verification_gap"] = gap.as_str().into();
        }
        result
    }
}

impl ToolOutput for PlanToolOutput {
    fn log_preview(&self) -> String {
        format!("{:?}", self.effect)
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
            "effect": self.effect,
            "revision": self.revision,
            "verification_gap": self.gap_holds_answer,
        }))
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let result = self.result();
        let printed = codex_code_mode::model_visible_tool_result(
            &ToolName::plain(UPDATE_PLAN_TOOL_NAME), &result,
        ).unwrap_or(result);
        let mut output = FunctionCallOutputPayload::from_text(printed.to_string());
        output.success = Some(true);

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        self.result()
    }
}
