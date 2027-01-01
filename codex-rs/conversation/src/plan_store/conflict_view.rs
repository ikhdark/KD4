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
use crate::plan_store::checklist::step_id_matches;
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
        withdrawn: &[String],
    ) -> serde_json::Value {
        let requested_steps = replacement.into_iter().flatten()
            .flat_map(|row| row.continues.iter().map(String::as_str))
            .chain(withdrawn.iter().map(String::as_str))
            .collect::<HashSet<_>>();
        let resolved = resolve.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let statuses = statuses.unwrap_or_default();
        let requested_indices = statuses.iter().filter_map(|row| row.index).collect::<HashSet<_>>();
        let requested_ids = statuses.iter().filter_map(|row| row.step_id.as_deref())
            .collect::<Vec<_>>();
        let activates = statuses.iter().any(|row| row.status == StepStatus::InProgress);
        let mut steps = PlanRepairRows::default();
        let mut other_steps = PlanRepairRows::default();
        for (index, row) in state.plan.iter().flat_map(|plan| &plan.plan).enumerate() {
            let id = state.lineage.step_id(&row.step);
            let is_requested = requested_steps.contains(id.as_str())
                || requested_indices.contains(&index)
                || requested_ids.iter().any(|requested| step_id_matches(&id, requested))
                || (!resolved.is_empty() && state.lineage.step_requirements.get(&id).is_some_and(
                    |ids| ids.iter().any(|id| resolved.contains(id.as_str())),
                ))
                || (activates && row.status == StepStatus::InProgress);
            if is_requested || replacement.is_some() {
                let mut view = serde_json::json!({
                    "index": index, "step_id": &id, "status": row.status,
                });
                if let Some(reason) = state.lineage.step_details.get(&id).and_then(|details| details.blocked.as_ref()) {
                    view["blocked"] = serde_json::json!(reason);
                }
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
        requested.extend(withdrawn.iter().map(String::as_str));
        for id in &requested {
            if let Some(row) = state.lineage.requirements.get(*id) {
                obligations.push(serde_json::json!({
                    "id": id, "status": row.status, "source": row.source,
                    "withdrawn": state.lineage.is_withdrawn(id),
                }));
            }
        }
        if let Some(inventory) = inventory {
            let mut seen = HashSet::new();
            let declarations = inventory.required.iter()
                .filter(|row| row.id.len() <= 128)
                .map(|row| (row.id.as_str(), format!("{INVENTORY_ID_PREFIX}{}", row.id)));
            let references = inventory.dispositions.iter().map(|row| row.id.as_str())
                .chain(inventory.findings.iter().map(|row| row.id.as_str()))
                .filter_map(|id| {
                    PlanLineage::existing_inventory_key(&state.lineage.requirements, id)
                        .ok().map(|key| (id, key))
                });
            for (id, key) in declarations.chain(references) {
                if let Some(row) = state.lineage.requirements.get(&key)
                    && let Some(item) = &row.inventory
                    && seen.insert(key.clone())
                {
                    let disposition = item.disposition.as_ref()
                        .map(|value| item.display_disposition(&key, value));
                    let mut detail = serde_json::json!({
                        "inventory_id": id, "active": !state.lineage.is_withdrawn(&key), "status": row.status,
                        "disposition_status": disposition.as_ref().map(|(status, _)| status),
                        "evidence_scope": disposition.map(|(_, scope)| scope),
                    });
                    if let Some(source) = &item.finding {
                        detail["finding"] = serde_json::json!(source);
                    }
                    obligations.push(detail);
                }
            }
        }
        let summary = state.plan.as_ref().map(|plan| state.lineage.obligation_summary(plan))
            .unwrap_or_default();
        let mut carried = PlanRepairRows::default();
        for requirement in state.plan.iter().flat_map(|plan| state.lineage.unrepresented_requirements(plan)) {
            let mut row = serde_json::json!(requirement.operation);
            row["id"] = serde_json::json!(requirement.id);
            if let Some(status) = requirement.status {
                row["status"] = serde_json::json!(status);
            }
            if requirement.text.len() <= 160 {
                row["requirement"] = serde_json::json!(requirement.text);
            } else {
                row["requirement_preview"] = serde_json::json!(quoted_step(requirement.text));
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
                "completed": summary.completed, "withdrawn": summary.withdrawn,
                "requested": obligations.rows, "requested_omitted": obligations.omitted,
                "carried": carried.rows, "carried_omitted": carried.omitted,
                "other_open_ids": other_open.rows, "other_open_omitted": other_open.omitted,
            },
        })
    }
}
