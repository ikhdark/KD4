//! Owns the derived plan view that turn execution uses to decide completion.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use sha2::Digest;
use sha2::Sha256;
use codex_protocol::plan_tool::StepStatus;

use super::PlanDelegationObservations;
use super::PlanStore;
use super::digest_plan_wire;
use super::APPROVED_PLAN_ID_PREFIX;
use super::lineage::PlanLineage;
use super::lineage::PlanObligationSummary;
use super::scope::PlanInputReference;

const STATUS_AND_RESOLUTION: &str = concat!(
    "Finish unfinished_steps, then set them completed: set[].step_id with plan_revision as expected_revision. ",
    "open_obligations are what completed steps alone do not close; next_operation says how. ",
    "resolve: name the ID in update_plan.resolve, at the earliest in the call that completes its unfinished_step_ids. ",
    "plan.continues: carry the exact ID in a new or replacement step; do not resolve it. ",
    "inventory.dispositions: use the qualified ID, in a separate update and only with the required evidence. ",
    "What the user no longer wants: name its IDs in withdrawn (root only), with the user's own words. ",
    "Recover missing lineage from the plan owner; if unavailable, report the gap. No route grants permission or proves closure.",
);

const LINEAGE_GAP: &str = "Part of the plan's history is missing, so its open work is not fully known.";
const MAX_SHOWN_CHARS: usize = 320;

/// One plain sentence for the user about each open step, and about each open
/// obligation that no open step carries.
fn open_work_sentences(
    lineage: &PlanLineage,
    plan: &codex_protocol::plan_tool::UpdatePlanArgs,
    unresolved: &[String],
) -> Vec<String> {
    let named = |kind: &str, text: &str| {
        let end = text.char_indices().nth(MAX_SHOWN_CHARS).map_or(text.len(), |(offset, _)| offset);
        let suffix = if end == text.len() { "" } else { " (excerpt)" };
        format!("{kind}: {:?}{suffix}.", &text[..end])
    };
    let steps = plan.plan.iter().filter(|step| step.status != StepStatus::Completed);
    let mut sentences = steps.clone().map(|step| named("Open plan step", &step.step)).collect::<Vec<_>>();
    let carried = steps
        .flat_map(|step| lineage.step_requirements.get(&lineage.step_id(&step.step)).into_iter().flatten())
        .collect::<BTreeSet<_>>();
    let mut delegations = 0;
    for id in unresolved.iter().filter(|id| !carried.contains(id)) {
        if lineage.is_delegation_row(id) {
            delegations += 1;
        } else if let Some(requirement) = lineage.requirements.get(id) {
            sentences.push(named("Open requirement", &requirement.text));
        } else {
            sentences.push(LINEAGE_GAP.to_owned());
        }
    }
    match delegations {
        0 => {}
        1 => sentences.push("Open delegated work: one task handed to a worker is not settled.".to_owned()),
        count => sentences.push(format!("Open delegated work: {count} tasks handed to workers are not settled.")),
    }
    sentences
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanExecutionSnapshot {
    pub revision: String,
    /// Checklist and original obligations, excluding the model's explanation.
    pub progress_revision: String,
    pub obligations: Arc<PlanObligationSummary>,
    /// What is still open, in sentences for the user.
    pub open_work: Arc<[String]>,
    /// Original authenticated inputs (including approved-plan rows), not model paraphrases.
    pub original_input_sources: Arc<BTreeMap<String, PlanInputReference>>,
    /// IDs explicitly completed by the owner, without what was withdrawn.
    pub completed_requirement_ids: Arc<BTreeSet<String>>,
    pub withdrawn_requirement_ids: Arc<BTreeSet<String>>,
    pub has_steps: bool,
    repair_lineage: Arc<PlanLineage>,
    repair_steps: Arc<[(String, StepStatus)]>,
}

impl PlanExecutionSnapshot {
    pub fn repair_lineage(&self) -> &PlanLineage {
        &self.repair_lineage
    }

    /// Complete current inventory for a refused answer or seal: the unfinished
    /// steps, and the obligations that completing them does not close. This is
    /// a correction locator, not a request to close every listed row.
    pub fn open_work_repair(
        &self,
        delegations: &PlanDelegationObservations,
    ) -> serde_json::Value {
        use serde_json::json;
        let mut rows = self.repair_lineage.pending_with_delegations(
            &self.obligations.unresolved,
            delegations,
        );
        let unfinished_steps = self.repair_steps.iter().enumerate()
            .filter(|(_, (_, status))| *status != StepStatus::Completed)
            .map(|(index, (id, status))| {
                for requirement in self.repair_lineage.step_requirements.get(id).into_iter().flatten() {
                    if self.repair_lineage.requirements.get(requirement)
                        .is_some_and(|own| self.repair_lineage.step_id(&own.text) == *id)
                    {
                        rows.remove(requirement);
                    } else if let Some(row) = rows.get_mut(requirement) {
                        if row["unfinished_step_ids"].is_null() {
                            row["unfinished_step_ids"] = json!([]);
                        }
                        if let Some(ids) = row["unfinished_step_ids"].as_array_mut() {
                            ids.push(json!(id));
                        }
                    }
                }
                json!({"index": index, "step_id": id, "status": status})
            })
            .collect::<Vec<_>>();
        for row in rows.values_mut().filter_map(serde_json::Value::as_object_mut) {
            // Existing requirement prose and historical dispositions are not
            // needed to route any ID and can dwarf its actionable locator.
            row.remove("requirement");
            row.remove("disposition");
        }
        json!({
            "plan_revision": self.revision,
            "status_and_resolution": STATUS_AND_RESOLUTION,
            "unfinished_steps": unfinished_steps,
            "open_obligations": rows,
        })
    }
}

impl PlanStore {
    pub async fn execution_snapshot(&self) -> Option<PlanExecutionSnapshot> {
        let current = self.current.lock().await;
        current
            .derived
            .execution
            .get_or_init(|| {
                let plan = current.plan.as_ref()?;
                let fallback;
                let lineage = if current.lineage.requirements.is_empty() {
                    let mut from_plan = PlanLineage::from_plan(Some(plan));
                    from_plan.lineage_gap = current.lineage.lineage_gap;
                    fallback = from_plan;
                    &fallback
                } else {
                    current.lineage.as_ref()
                };
                let obligations = lineage.obligation_summary(plan);
                let open_work = open_work_sentences(lineage, plan, &obligations.unresolved).into();
                let progress_revision = digest_plan_wire(&(
                    "codex_plan_progress_v2", &plan.plan, current.lineage_digest.0, !lineage.lineage_gap,
                ));
                Some(PlanExecutionSnapshot {
                    revision: current.revision().to_string(),
                    progress_revision,
                    obligations: Arc::new(obligations),
                    open_work,
                    original_input_sources: Arc::new(lineage.requirements.iter()
                        .filter_map(|(id, requirement)| {
                            let source = requirement.source.as_ref()?;
                            (id.starts_with(APPROVED_PLAN_ID_PREFIX)
                                || hex::encode(Sha256::digest(requirement.text.as_bytes())) == source.sha256)
                                .then(|| (id.clone(), source.clone()))
                        })
                        .collect()),
                    completed_requirement_ids: Arc::new(lineage.requirements.iter()
                        .filter(|(_, requirement)| PlanLineage::requirement_completed(requirement))
                        .map(|(id, _)| id.clone()).collect()),
                    withdrawn_requirement_ids: Arc::new(lineage.withdrawn.keys().cloned().collect()),
                    has_steps: !plan.plan.is_empty(),
                    repair_lineage: if std::ptr::eq(lineage, current.lineage.as_ref()) {
                        Arc::clone(&current.lineage)
                    } else {
                        Arc::new(lineage.clone())
                    },
                    repair_steps: plan.plan.iter()
                        .map(|step| (lineage.step_id(&step.step), step.status)).collect(),
                })
            })
            .clone()
            .map(|mut snapshot| {
                if snapshot.revision != current.revision() {
                    snapshot.revision = current.revision().to_owned();
                }
                snapshot
            })
    }
}
