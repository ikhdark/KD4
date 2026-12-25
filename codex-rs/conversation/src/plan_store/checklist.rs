use super::checklist_completion_authority;
use super::INVENTORY_ID_PREFIX;
use super::InventoryUpdate;
use super::PlanLineage;
use super::PlanState;
use super::PlanStatusUpdate;
use super::PlanStepArg;
use super::PlanStore;
use super::PlanToolArgs;
use super::SupersededStep;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

const IN_PROGRESS_CONFLICT: &str =
    "update_plan permits at most one in_progress step at a time; no changes were made.";

/// An individual error section is capped by serialized bytes. Exact identities
/// are never truncated; the enclosing view gives counts for omitted rows.
#[derive(Serialize)]
struct PlanRepairRows {
    rows: Vec<serde_json::Value>,
    #[serde(skip)]
    remaining: usize,
    omitted: usize,
}

impl Default for PlanRepairRows {
    fn default() -> Self {
        // Rows cost their payload plus a separator; reserve the final bracket.
        Self { rows: Vec::new(), remaining: 4095, omitted: 0 }
    }
}

impl PlanRepairRows {
    fn push_lazy(&mut self, row: impl FnOnce() -> serde_json::Value) {
        if self.rows.len() == 24 {
            self.omitted += 1;
        } else {
            self.push(row());
        }
    }

    fn push(&mut self, row: serde_json::Value) {
        if self.rows.len() < 24
            && let Some(remaining) = self.remaining.checked_sub(row.to_string().len() + 1)
        {
            self.rows.push(row);
            self.remaining = remaining;
        } else {
            self.omitted += 1;
        }
    }
}

impl PlanToolArgs {
    /// Keep the handler's early preflight and the owner's validation identical.
    pub fn validate_full_plan_in_progress(plan: &[PlanStepArg]) -> Result<(), String> {
        let active = || plan.iter().enumerate()
            .filter(|(_, item)| item.status == StepStatus::InProgress);
        if active().take(2).count() < 2 {
            return Ok(());
        }
        let mut repair = PlanRepairRows::default();
        for (index, item) in active() {
            repair.push_lazy(|| serde_json::json!({"index": index, "step_preview": quoted_step(&item.step)}));
        }
        Err(format!(
            "{IN_PROGRESS_CONFLICT} Keep exactly one and mark every other in_progress step completed if finished or pending if unfinished. Check the submitted plan for omitted rows: {}",
            serde_json::json!(repair)
        ))
    }

    pub(super) fn primary_action_count(&self) -> usize {
        usize::from(self.plan.is_some())
            + usize::from(self.set.is_some())
            + usize::from(!self.pin.is_empty())
            + usize::from(self.inventory.is_some())
    }

    pub fn validate_operation(&self) -> Result<(), String> {
        match self.primary_action_count() {
            1 if self.inventory.is_some() && !self.resolve.is_empty() => {
                Err("inventory reconciliation is separate from checklist resolve; no changes were made".into())
            }
            1 => Ok(()),
            0 if !self.resolve.is_empty() => {
                if self.explanation.is_some() || self.expected_step_revisions.is_some() {
                    return Err("resolve-only cannot edit the explanation or use expected_step_revisions; no changes were made".into());
                }
                Ok(())
            }
            _ => Err("provide exactly one of plan, set, a nonempty pin or inventory, or use resolve with the current expected_revision; no changes were made".into()),
        }
    }

    pub fn bind_closure_scope(&mut self, turn_id: &str, intent_epoch: u64, mutation_revision: u64) {
        self.closure_scope = Some((turn_id.to_owned(), intent_epoch, mutation_revision));
    }

    /// Only exact, identity-addressed completion is eligible. Explanation is
    /// bound as payload, never used to identify scope or authorize completion.
    pub(super) fn closure_fingerprint(&self, current: &PlanState) -> Option<[u8; 32]> {
        let expected_revision = self.expected_revision.as_ref()?;
        let scope = self.closure_scope.as_ref()?;
        let plan = current.plan.as_ref()?;
        if self.expected_step_revisions.is_some()
            || self.scope_change_reviewed_revision.is_some()
            || !self.superseded.is_empty()
            || !self.scope_change_instructions.is_empty()
            || !self.scope_change_refs.is_empty()
        {
            return None;
        }
        match (&self.plan, &self.inventory) {
            (Some(steps), None) if !self.resolve.is_empty()
                && steps.len() == plan.plan.len()
                && steps.iter().zip(&plan.plan).all(|(requested, prior)| {
                    requested.status == StepStatus::Completed
                        && requested.step == prior.step
                        && requested.continues.len() == 1
                        && requested.continues[0] == current.lineage.step_id(&prior.step)
                }) => {}
            (None, None) if self.primary_action_count() == 0 && !self.resolve.is_empty() => {}
            (None, Some(inventory)) if inventory.required.is_empty()
                && !inventory.dispositions.is_empty()
                && inventory.dispositions.iter().all(|row| {
                    row.status.closes()
                }) => {}
            _ => return None,
        }
        let binding = serde_json::to_vec(&(
            expected_revision, scope, &self.plan, &self.resolve, &self.inventory,
            &self.validated_receipts, &self.explanation,
        )).ok()?;
        Some(Sha256::digest(binding).into())
    }

    pub(super) fn needs_scope_inputs(&self, current: &PlanState) -> bool {
        let previous = current.plan.as_ref();
        ((self.plan.is_some() || self.inventory.is_some()) && previous.is_none())
            || self.anchors_new_work(current)
            || !self.pin.is_empty() || !self.superseded.is_empty() || self.plan.as_ref().is_some_and(|plan| {
            (!self.scope_change_instructions.is_empty() || !self.scope_change_refs.is_empty())
                && (previous.is_none_or(|old| old.plan.len() != plan.len()
                    || old.plan.iter().zip(plan).any(|(old, new)| old.step != new.step))
                    || plan.iter().any(|step| !step.continues.is_empty()))
        })
    }

    pub(super) fn anchors_new_work(&self, current: &PlanState) -> bool {
        self.anchor_work_input
            && (self.inventory.as_ref().is_some_and(|update| !update.required.is_empty())
                || self.plan.as_ref().zip(current.plan.as_ref()).is_some_and(|(plan, old)| {
                    old.plan.len() != plan.len()
                        || old.plan.iter().zip(plan).any(|(old, new)| {
                            // A row already carries its own lineage. A self-continuation
                            // in a retry or explicit resolve isn't a new work anchor.
                            old.step != new.step || old.status != new.status
                                || (!new.continues.is_empty() && {
                                    let own_id = current.lineage.step_id(&old.step);
                                    new.continues.iter().any(|id| *id != own_id)
                                })
                        })
                        || !self.superseded.is_empty()
                }))
    }
}

impl PlanStore {
    pub(super) fn conflict_view(
        state: &PlanState,
        revision: &str,
        replacement: Option<&[PlanStepArg]>,
        statuses: Option<&[PlanStatusUpdate]>,
        inventory: Option<&InventoryUpdate>,
        resolve: &[String],
        superseded: &[SupersededStep],
    ) -> serde_json::Value {
        let requested_steps = replacement.into_iter().flatten()
            .flat_map(|row| row.continues.iter().map(String::as_str))
            .chain(superseded.iter().map(|row| row.step_id.as_str()))
            .collect::<HashSet<_>>();
        let resolved = resolve.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let statuses = statuses.unwrap_or_default();
        let requested_indices = statuses.iter().filter_map(|row| row.index).collect::<HashSet<_>>();
        let requested_ids = statuses.iter().filter_map(|row| row.step_id.as_deref())
            .collect::<HashSet<_>>();
        let activates = statuses.iter().any(|row| row.status == StepStatus::InProgress);
        let mut steps = PlanRepairRows::default();
        let mut other_steps = PlanRepairRows::default();
        let mut represented = HashSet::new();
        for (index, row) in state.plan.iter().flat_map(|plan| &plan.plan).enumerate() {
            let id = state.lineage.step_id(&row.step);
            for requirement_id in state.lineage.step_requirements.get(&id).into_iter().flatten() {
                if state.lineage.requirements.get(requirement_id)
                    .is_some_and(|requirement| requirement.text == row.step)
                {
                    represented.insert(requirement_id.as_str());
                }
            }
            let is_requested = requested_steps.contains(id.as_str())
                || requested_indices.contains(&index)
                || requested_ids.contains(id.as_str())
                || id.char_indices().map(|(len, _)| len).filter(|len| *len >= 8)
                    .any(|len| requested_ids.contains(&id[..len]))
                || (!resolved.is_empty() && state.lineage.step_requirements.get(&id).is_some_and(
                    |ids| ids.iter().any(|id| resolved.contains(id.as_str())),
                ))
                || (activates && row.status == StepStatus::InProgress);
            if is_requested || replacement.is_some() {
                let version = state.lineage.step_revision(&id);
                let mut view = serde_json::json!({
                    "index": index, "step_id": id, "step_revision": version, "status": row.status,
                });
                if row.step.len() <= 160 {
                    view["step"] = serde_json::json!(row.step);
                } else {
                    view["step_preview"] = serde_json::json!(quoted_step(&row.step));
                }
                if is_requested {
                    steps.push(view);
                } else {
                    other_steps.push(view);
                }
            } else {
                other_steps.omitted += 1;
            }
        }
        let mut obligations = PlanRepairRows::default();
        let mut requested = resolved;
        requested.extend(superseded.iter().map(|row| row.step_id.as_str()));
        for id in &requested {
            if let Some(row) = state.lineage.requirements.get(*id) {
                obligations.push(serde_json::json!({
                    "id": id, "status": row.status, "source": row.source,
                    "superseded": state.lineage.authorized_supersession(id).is_some(),
                }));
            }
        }
        if let Some(inventory) = inventory {
            let mut seen = HashSet::new();
            let declarations = inventory.required.iter()
                .filter(|row| row.id.len() <= 128)
                .map(|row| (row.id.as_str(), format!("{INVENTORY_ID_PREFIX}{}", row.id)));
            let dispositions = inventory.dispositions.iter().filter_map(|row| {
                PlanLineage::existing_inventory_key(&state.lineage.requirements, &row.id)
                    .ok().map(|key| (row.id.as_str(), key))
            });
            for (id, key) in declarations.chain(dispositions) {
                if let Some(row) = state.lineage.requirements.get(&key)
                    && let Some(item) = &row.inventory
                    && seen.insert(key.clone())
                {
                    let disposition = item.disposition.as_ref()
                        .map(|value| item.display_disposition(&key, value));
                    obligations.push(serde_json::json!({
                        "inventory_id": id, "active": state.lineage.authorized_supersession(&key).is_none(), "status": row.status,
                        "disposition_status": disposition.as_ref().map(|(status, _)| status),
                        "evidence_scope": disposition.map(|(_, scope)| scope),
                    }));
                }
            }
        }
        let summary = state.plan.as_ref().map(|plan| state.lineage.obligation_summary(plan))
            .unwrap_or_default();
        let mut carried = PlanRepairRows::default();
        for id in &summary.unresolved {
            let Some(requirement) = state.lineage.requirements.get(id)
                .filter(|row| row.source.is_none() && row.inventory.is_none()
                    && !represented.contains(id.as_str()))
            else {
                continue;
            };
            let mut row = serde_json::json!({"id": id, "status": requirement.status});
            if requirement.text.len() <= 160 {
                row["requirement"] = serde_json::json!(requirement.text);
            } else {
                row["requirement_preview"] = serde_json::json!(quoted_step(&requirement.text));
            }
            carried.push(row);
        }
        let mut other_open = PlanRepairRows::default();
        if replacement.is_some() {
            for id in summary.unresolved.iter().filter(|id| !requested.contains(id.as_str())) {
                other_open.push(serde_json::json!(id));
            }
        }
        serde_json::json!({
            "revision": revision, "steps": steps.rows, "other_steps": other_steps.rows,
            "repair_steps_omitted": steps.omitted, "other_steps_omitted": other_steps.omitted,
            "obligations": {
                "unresolved_count": summary.unresolved.len(),
                "completed": summary.completed, "superseded": summary.superseded,
                "requested": obligations.rows, "requested_omitted": obligations.omitted,
                "carried": carried.rows, "carried_omitted": carried.omitted,
                "other_open_ids": other_open.rows, "other_open_omitted": other_open.omitted,
            },
            "completion_authority": checklist_completion_authority(),
        })
    }

    pub(super) fn status_plan(
        current: &Option<UpdatePlanArgs>,
        lineage: &PlanLineage,
        updates: Vec<PlanStatusUpdate>,
        explanation: Option<String>,
        revision_checked: bool,
        expected_step_revisions: Option<&BTreeMap<String, u64>>,
        revision: &str,
    ) -> Result<UpdatePlanArgs, String> {
        let current = current.as_ref().ok_or("create a plan before updating statuses")?;
        let mut next = current.clone();
        if updates.is_empty() {
            return Err("set must contain at least one status update".to_string());
        }
        // Positions change when the plan is revised; only a checked revision
        // or a sampling fence that saw nothing but its own status updates
        // proves an index refers to the plan the caller read.
        if !revision_checked && updates.iter().any(|update| update.index.is_some()) {
            return Err(format!(
                "index-based status updates require expected_revision once the plan changed since this sampling step began, other than by this step's own status updates; current revision is {revision}. Use step_id for stable addressing. When changing the status of a versioned step, also supply its current expected_step_revisions entry or expected_revision; an unchanged status may be idempotent. No changes were made."
            ));
        }
        let mut seen = HashSet::new();
        let mut activated = HashSet::new();
        let mut by_step_id = false;
        // A single ID lookup is already one scan. In a batch, resolve and sort
        // identities once so every exact or abbreviated lookup reuses them.
        let step_index = (updates.iter().filter(|update| update.step_id.is_some()).take(2).count() == 2)
            .then(|| {
                let mut steps = next.plan.iter().enumerate()
                    .map(|(index, step)| (lineage.step_id(&step.step), index))
                    .collect::<Vec<_>>();
                steps.sort_unstable();
                steps
            });
        for update in updates {
            by_step_id |= update.step_id.is_some();
            let index = match (update.index, update.step_id.as_deref()) {
                (Some(index), None) => index,
                (None, Some(id)) => {
                    let matches_id = |current_id: &str| {
                        current_id == id || (id.len() >= 8 && current_id.starts_with(id))
                    };
                    let matches = if let Some(steps) = &step_index {
                        let start = steps.partition_point(|(current_id, _)| current_id.as_str() < id);
                        steps[start..].iter()
                            .take_while(|(current_id, _)| matches_id(current_id))
                            .map(|(_, index)| *index)
                            .take(2).collect::<Vec<_>>()
                    } else {
                        next.plan.iter().enumerate()
                            .filter(|(_, item)| matches_id(&lineage.step_id(&item.step)))
                            .map(|(index, _)| index)
                            .take(2).collect()
                    };
                    if matches.len() != 1 {
                        let mut repair = PlanRepairRows::default();
                        for (index, item) in next.plan.iter().enumerate() {
                            let current_id = lineage.step_id(&item.step);
                            if matches.is_empty() || matches_id(&current_id) {
                                repair.push_lazy(|| serde_json::json!({
                                    "index": index, "step_revision": lineage.step_revision(&current_id),
                                    "step_id": current_id, "step_preview": quoted_step(&item.step),
                                    "status": current.plan[index].status,
                                }));
                            }
                        }
                        return Err(format!(
                            "unknown, too short, or ambiguous plan step ID {}; use a full ID or a unique prefix of at least 8 characters. No changes were made. Current repair rows at revision {revision} (consult the latest full_v1 plan receipt for omitted rows): {}",
                            quoted_step(id), serde_json::json!(repair)
                        ));
                    }
                    matches[0]
                }
                _ => return Err("provide exactly one of index or step_id per status update".into()),
            };
            if !seen.insert(index) {
                return Err(format!("duplicate plan index {index}"));
            }
            let item = next
                .plan
                .get_mut(index)
                .ok_or_else(|| format!("plan index {index} is out of range"))?;
            let id = lineage.step_id(&item.step);
            let version = lineage.step_revision(&id);
            let expected = expected_step_revisions.and_then(|versions| versions.get(&id));
            if expected.is_some_and(|expected| *expected != version)
                || (!revision_checked
                    && version != 0
                    && expected.is_none()
                    && item.status != update.status)
            {
                return Err(format!(
                    "stale or missing step revision for {id}; current step revision is {version}. Supply expected_step_revisions or expected_revision. No changes were made"
                ));
            }
            if update.status == StepStatus::InProgress {
                activated.insert(index);
            }
            item.status = update.status;
        }
        if next.plan.iter().filter(|item| item.status == StepStatus::InProgress).take(2).count() > 1 {
            // Never infer that the earlier step finished: completion is the
            // caller's claim. Name the conflict and how to repair it instead.
            return Err(in_progress_conflict(&next, lineage, &activated, by_step_id, revision));
        }
        if explanation.is_some() {
            next.explanation = explanation;
        }
        Ok(next)
    }
}

pub(super) fn account_for_removed_steps(
    previous: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    mapped: &HashSet<&str>,
    next: &[PlanStepArg],
    superseded: &[SupersededStep],
    explanation: Option<String>,
) -> Result<Option<String>, String> {
    let previous_steps = previous
        .into_iter()
        .flat_map(|plan| &plan.plan)
        .map(|item| (lineage.step_id(&item.step), item))
        .collect::<Vec<_>>();
    let previous_by_id = previous_steps
        .iter()
        .map(|(id, item)| (id.as_str(), *item))
        .collect::<HashMap<_, _>>();
    let retained = next
        .iter()
        .map(|item| item.step.as_str())
        .collect::<HashSet<_>>();
    let mut continued = HashSet::new();
    for item in next {
        for id in &item.continues {
            if lineage.requirements.get(id).is_some_and(|r| r.inventory.is_some()) {
                return Err(format!("inventory ID {id:?} cannot be carried by a checklist row; no changes were made"));
            }
            if !previous_by_id.contains_key(id.as_str()) && lineage.orphan(id, mapped).is_none() {
                if let Some((carrier, _)) = lineage.step_requirements.iter()
                    .find(|(_, requirements)| requirements.contains(id))
                {
                    let step = previous_by_id.get(carrier.as_str())
                        .map(|item| format!(" {}", quoted_step(&item.step))).unwrap_or_default();
                    return Err(format!(
                        "step {} continues {id}, which step {carrier}{step} already carries; omit it from continues. If it is still unresolved, use resolve once its work is complete. No changes were made.",
                        quoted_step(&item.step)
                    ));
                }
                return Err(format!(
                    "step {} continues unknown step or unresolved orphan ID {id}; use returned step_ids or unresolved orphan IDs from retained plan obligations. No changes were made.",
                    quoted_step(&item.step)
                ));
            }
            continued.insert(id.as_str());
        }
    }
    let retirement = |step: &str, reason: &str| {
        format!("Scope retirement proposal {}: {reason}", quoted_step(step))
    };
    let mut dropped = HashSet::new();
    let mut records = Vec::new();
    for entry in superseded {
        if let Some(orphan) = lineage.orphan(&entry.step_id, mapped) {
            let reason = entry.reason.trim();
            if reason.is_empty()
                || !dropped.insert(entry.step_id.as_str())
                || continued.contains(entry.step_id.as_str())
            {
                return Err("an orphan must be continued or superseded with one non-empty reason, not both; no changes were made".into());
            }
            records.push(retirement(&orphan.text, reason));
            continue;
        }
        let Some(original) = previous_by_id.get(entry.step_id.as_str()) else {
            return Err(format!(
                "superseded names unknown step ID {}; no changes were made",
                entry.step_id
            ));
        };
        if original.status == StepStatus::Completed || retained.contains(original.step.as_str()) {
            return Err(format!(
                "superseded applies only to unfinished steps this revision removes, not {}; no changes were made",
                quoted_step(&original.step)
            ));
        }
        let reason = entry.reason.trim();
        if reason.is_empty() || !dropped.insert(entry.step_id.as_str()) {
            return Err(format!(
                "each superseded step needs exactly one non-empty reason; check {}. No changes were made.",
                entry.step_id
            ));
        }
        records.push(retirement(&original.step, reason));
    }
    let mut unaccounted = PlanRepairRows::default();
    for (id, item) in previous_steps.iter().filter(|(id, item)| {
        item.status != StepStatus::Completed
            && !retained.contains(item.step.as_str())
            && !continued.contains(id.as_str())
            && !dropped.contains(id.as_str())
    }) {
        unaccounted.push_lazy(|| serde_json::json!({"step_id": id, "step_preview": quoted_step(&item.step), "status": item.status}));
    }
    if !unaccounted.rows.is_empty() || unaccounted.omitted != 0 {
        return Err(format!(
            "every unfinished step a plan revision removes must be carried forward or superseded; no changes were made. Add each ID to `continues` on the step that carries its obligations, or list it in `superseded` with the user-authorized reason. Compare with the latest full_v1 plan receipt for omitted rows: {}",
            serde_json::json!(unaccounted)
        ));
    }
    if records.is_empty() {
        return Ok(explanation);
    }
    let mut stored = explanation
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    for record in records {
        if !stored.is_empty() {
            stored.push('\n');
        }
        stored.push_str(&record);
    }
    Ok(Some(stored))
}

pub fn quoted_step(step: &str) -> String {
    const MAX_CHARS: usize = 80;
    let mut text = step.chars().take(MAX_CHARS).collect::<String>();
    if step.chars().nth(MAX_CHARS).is_some() {
        text.push_str("...");
    }
    format!("{text:?}")
}

/// Explains a status update that would leave several steps `in_progress`.
fn in_progress_conflict(
    plan: &UpdatePlanArgs,
    lineage: &PlanLineage,
    activated: &HashSet<usize>,
    by_step_id: bool,
    revision: &str,
) -> String {
    let active = || plan.plan.iter().enumerate()
        .filter(|(_, item)| item.status == StepStatus::InProgress);
    let keep = active().find(|(index, _)| activated.contains(index))
        .or_else(|| active().next());
    let mut repair = PlanRepairRows::default();
    let mut push = |index: usize, item: &PlanItemArg, status: StepStatus| repair.push_lazy(|| {
        let id = lineage.step_id(&item.step);
        let address = if by_step_id {
            serde_json::json!({"step_id": id, "status": status})
        } else {
            serde_json::json!({"index": index, "status": status})
        };
        serde_json::json!({
            "index": index, "step_revision": lineage.step_revision(&id), "step_id": id,
            "step_preview": quoted_step(&item.step), "set_by_this_call": activated.contains(&index),
            "suggested_update": address,
        })
    });
    // Show the proposed kept row and the previously active rows first.
    if let Some((index, item)) = keep {
        push(index, item, StepStatus::InProgress);
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && !activated.contains(index))
    {
        push(index, item, StepStatus::Pending);
    }
    for (index, item) in active().filter(|(index, _)| keep.is_none_or(|(kept, _)| *index != kept)
        && activated.contains(index))
    {
        push(index, item, StepStatus::Pending);
    }
    format!(
        "{IN_PROGRESS_CONFLICT} In the corrected call, mark each other step completed only if finished or pending to pause it. Consult the latest full_v1 plan receipt and the submitted set for omitted rows. Repair rows at revision {revision}: {}",
        serde_json::json!(repair)
    )
}
