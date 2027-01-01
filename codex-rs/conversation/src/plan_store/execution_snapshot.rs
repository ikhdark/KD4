//! Owns the derived plan view that turn execution uses to decide completion.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use sha2::Digest;
use sha2::Sha256;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::pending::NextOperation;

use super::PlanDelegationObservations;
use super::PlanStore;
use super::digest_plan_wire;
use super::APPROVED_PLAN_ID_PREFIX;
use super::lineage::PlanLineage;
use super::lineage::PlanObligationSummary;
use super::scope::PlanInputReference;
use super::step_graph::StepStates;
use crate::plan_store::repair_rows::quoted_step;

const STATUS_AND_RESOLUTION: &str = concat!(
    "Finish unfinished_steps, then set them completed by set[].step_id. ",
    "open_obligations are what completed steps alone do not close; next_operation says how. ",
    "plan.continues: carry the exact ID in a new or replacement step. ",
    "inventory.dispositions: use the qualified ID, only with the required evidence. ",
    "What the user no longer wants: name its IDs in withdrawn (root only). ",
    "Recover missing lineage from the plan owner; if unavailable, report the gap. No route grants permission or proves closure.",
);

/// Sent beside the unfinished steps, so that it never takes the place of a row.
pub const STEPS_THAT_CANNOT_GO_ON: &str = concat!(
    "A step that cannot go on without something you cannot get: set it blocked, with what is missing as reason. ",
    "Rows with blocked or waits_for (row indexes) cannot go on yet; the others can, so do those first.",
);

const LINEAGE_GAP: &str = "Part of the plan's history is missing, so its open work is not fully known.";
const MAX_SHOWN_CHARS: usize = 320;

/// The obligations that the open steps carry.
fn carried_by_open_steps<'a>(
    lineage: &'a PlanLineage,
    plan: &codex_protocol::plan_tool::UpdatePlanArgs,
) -> BTreeSet<&'a String> {
    plan.plan.iter().filter(|step| step.status != StepStatus::Completed)
        .flat_map(|step| lineage.step_requirements.get(&lineage.step_id(&step.step)).into_iter().flatten())
        .collect()
}

/// One plain sentence for the user about each open step, and about each open
/// obligation that no open step carries.
fn open_work_sentences(
    lineage: &PlanLineage,
    plan: &codex_protocol::plan_tool::UpdatePlanArgs,
    states: Option<&StepStates>,
    carried: &BTreeSet<&String>,
    unresolved: &[String],
) -> Vec<String> {
    let named = |kind: &str, text: &str| {
        let end = text.char_indices().nth(MAX_SHOWN_CHARS).map_or(text.len(), |(offset, _)| offset);
        let suffix = if end == text.len() { "" } else { " (excerpt)" };
        format!("{kind}: {:?}{suffix}.", &text[..end])
    };
    let mut sentences = Vec::new();
    for (index, step) in plan.plan.iter().enumerate().filter(|(_, step)| step.status != StepStatus::Completed) {
        if let Some(reason) = states.and_then(|states| states.block(index)) {
            sentences.push(format!("{} {}", named("Blocked plan step", &step.step), named("Reason", reason)));
        } else if !states.is_some_and(|states| states.is_parent(index)) {
            // The open parts of a step say what is left of it.
            sentences.push(named("Open plan step", &step.step));
        }
    }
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
    /// What the open steps can do now. Absent for a flat checklist.
    pub step_states: Option<Arc<StepStates>>,
    /// Open obligations that no open step carries, such as delegated work.
    open_beside_steps: bool,
    /// The user wrote into the running turn while the plan was open.
    steered: bool,
    /// The step in progress: its position, ID and shortened text.
    pub active_step: Option<(usize, String, String)>,
    repair_lineage: Arc<PlanLineage>,
    repair_steps: Arc<[(String, StepStatus)]>,
}

impl PlanExecutionSnapshot {
    pub fn repair_lineage(&self) -> &PlanLineage {
        &self.repair_lineage
    }

    /// The steps that were reported as unable to go on, each with the revision of that report.
    pub fn blocked_steps(&self) -> BTreeSet<(String, u64)> {
        self.step_states.iter().flat_map(|states| &states.blocked)
            .filter_map(|row| {
                let (id, _) = self.repair_steps.get(row.index())?;
                Some((id.clone(), self.repair_lineage.step_revisions.get(id).copied().unwrap_or_default()))
            })
            .collect()
    }

    /// Whether nothing open can go on: each open step is blocked or waits for a blocked one.
    pub fn only_blocked_work(&self) -> bool {
        !self.open_beside_steps
            && self.step_states.as_ref().is_some_and(|states| states.ready.is_empty() && !states.blocked.is_empty())
    }

    /// The step in progress, when it is all that is left and nobody has reported on it since. An
    /// answer does not show whether the step is done, so its status stays as it is. Nor is it worth
    /// another request. None when the user wrote into this turn: closing the plan is what shows the
    /// model those messages.
    pub fn unreported_step(&self) -> Option<&str> {
        let states = self.step_states.as_deref();
        let mut open = self.repair_steps.iter().enumerate()
            .filter(|(index, (_, status))| *status != StepStatus::Completed
                && !states.is_some_and(|states| states.is_parent(*index)));
        let (index, (id, status)) = open.next()?;
        (open.next().is_none() && *status == StepStatus::InProgress
            && !self.open_beside_steps && !self.steered
            && states.and_then(|states| states.block(index)).is_none())
            .then_some(id.as_str())
    }

    pub fn has_unfinished_steps(&self) -> bool {
        self.repair_steps.iter().any(|(_, status)| *status != StepStatus::Completed)
    }

    /// Whether every open obligation is one that nothing can close any more.
    pub fn can_only_report(&self, delegations: &PlanDelegationObservations) -> bool {
        let rows = self.repair_lineage.pending_with_delegations(&self.obligations.unresolved, delegations);
        !rows.is_empty() && rows.values().all(|row| row["next_operation"] == serde_json::json!(NextOperation::ReportGap))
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
            .filter_map(|(index, (id, status))| {
                // Whatever this step carries closes with it.
                for requirement in self.repair_lineage.step_requirements.get(id).into_iter().flatten() {
                    rows.remove(requirement);
                }
                let states = self.step_states.as_deref();
                let block = states.and_then(|states| states.block(index));
                if block.is_none() && states.is_some_and(|states| states.is_parent(index)) {
                    return None;
                }
                let mut row = json!({"index": index, "step_id": id, "status": status});
                if let Some(reason) = block {
                    row["blocked"] = json!(reason);
                }
                if let Some(rows) = states.and_then(|states| states.waits_for(index)) {
                    row["waits_for"] = json!(rows);
                }
                Some(row)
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
                let states = lineage.step_states(plan);
                let carried = carried_by_open_steps(lineage, plan);
                let open_work = open_work_sentences(
                    lineage, plan, states.as_ref(), &carried, &obligations.unresolved,
                ).into();
                let open_beside_steps = obligations.unresolved.iter().any(|id| !carried.contains(id));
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
                    step_states: states.map(Arc::new),
                    open_beside_steps,
                    steered: false,
                    active_step: plan.plan.iter().enumerate()
                        .find(|(_, step)| step.status == StepStatus::InProgress)
                        .map(|(index, step)| (index, lineage.step_id(&step.step), quoted_step(&step.step))),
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
                // A message changes this without changing the plan.
                snapshot.steered = current.later_messages.steered();
                snapshot
            })
    }
}
