//! Owns the update_plan result shape returned to the model.

use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Serialize;

use super::lineage::PlanLineage;
use super::lineage::PlanObligationSummary;

/// Native `update_plan` result for the model.
#[derive(Serialize)]
pub struct PlanToolResponse {
    pub current_plan: UpdatePlanArgs,
    pub obligations: PlanObligationSummary,
    pub completion_authority: String,
    #[serde(skip_serializing_if = "PlanLineage::is_empty")]
    pub lineage: PlanLineage,
    /// Model results project active lineage; durable snapshots retain history.
    pub lineage_complete: bool,
    pub revision: String,
    pub step_ids: Vec<String>,
    pub message: String,
    pub effect: String,
    pub no_progress: bool,
}

const CHECKLIST_COMPLETION_AUTHORITY: &str = "checklist_only";

pub fn checklist_completion_authority() -> String {
    CHECKLIST_COMPLETION_AUTHORITY.to_string()
}
