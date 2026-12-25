//! Owns the reconciliation view returned when a plan update is refused as stale.

use std::collections::BTreeSet;
use std::collections::HashSet;

use codex_protocol::plan_tool::StepStatus;

use crate::plan_store::INVENTORY_ID_PREFIX;
use crate::plan_store::InventoryUpdate;
use crate::plan_store::PlanLineage;
use crate::plan_store::PlanState;
use crate::plan_store::PlanStatusUpdate;
use crate::plan_store::PlanStepArg;
use crate::plan_store::PlanStore;
use crate::plan_store::SupersededStep;
use crate::plan_store::checklist_completion_authority;
use crate::plan_store::repair_rows::PlanRepairRows;
use crate::plan_store::repair_rows::quoted_step;

impl PlanStore {
    pub(in crate::plan_store) fn conflict_view(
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
}
