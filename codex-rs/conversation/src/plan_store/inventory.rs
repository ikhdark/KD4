use super::APPROVED_PLAN_ID_PREFIX;
use super::DELEGATION_ID_PREFIX;
use super::PLAN_LINEAGE_GAP_TEXT;
use super::mapped_requirement_ids;
use super::INVENTORY_ID_PREFIX;
use super::InventoryDisposition;
use super::InventoryDispositionUpdate;
use super::InventoryEntry;
use super::InventoryItem;
use super::InventoryStatus;
use super::InventoryUpdate;
use super::PlanLineage;
use super::PlanRequirement;
use super::WorkerEvidenceRequirement;
use codex_agent_task_store::PlanWorkerProofTarget;
use codex_agent_task_store::VerifiedPlanWorkerProof;
use codex_protocol::plan_tool::StepStatus;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;

impl WorkerEvidenceRequirement {
    fn matches(&self, proof: &VerifiedPlanWorkerProof) -> bool {
        self.assignment_id == proof.target.assignment_id
            && self.criterion_id == proof.target.criterion_id
            && self.requirement == proof.requirement
    }
}

impl InventoryStatus {
    pub(super) fn closes(self) -> bool {
        matches!(self, Self::Verified | Self::NoDefect)
    }
}

impl InventoryUpdate {
    pub fn has_worker_evidence(&self) -> bool {
        self.required.iter().any(|row| row.worker_evidence.is_some())
            || self.worker_proofs().next().is_some()
    }

    pub fn worker_proofs(&self) -> impl Iterator<Item = &PlanWorkerProofTarget> {
        self.dispositions.iter().filter_map(|row| row.worker_proof.as_ref())
    }

    pub fn validation_receipts(&self) -> impl Iterator<Item = &str> {
        self.dispositions.iter().filter_map(|update| update.validation_receipt_id.as_deref())
    }
}

impl PlanLineage {
    /// Receipt-only guidance for an exhausted checklist, including a pin- or
    /// inventory-only plan. Never treat absence of a row as proof of completion.
    pub fn pending_after_checklist(&self, unresolved: &[String]) -> BTreeMap<String, serde_json::Value> {
        let mapped = mapped_requirement_ids(&self.step_requirements);
        unresolved.iter().map(|id| {
            let Some(row) = self.requirements.get(id) else {
                return (id.clone(), serde_json::json!({
                    "kind": "lineage", "owner": "plan_store", "source": null,
                    "required_evidence": PLAN_LINEAGE_GAP_TEXT, "next_operation": "recover_history",
                }));
            };
            let detail = if let Some(item) = &row.inventory {
                // Keep the qualified obligation ID as the disposition key:
                // external IDs can themselves start with "inventory:".
                let external = id.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(id);
                let mut detail = self.render_inventory_row(id, row, item);
                let (kind, owner, evidence, operation) = if item.native_followup {
                    ("delegation", "native_followup", "exact native follow-up settlement", "await_owner")
                } else if external.starts_with(DELEGATION_ID_PREFIX) {
                    ("delegation", "parent", "reconcile assigned and remaining work; native follow-ups require owner settlement", "inventory.dispositions")
                } else if item.validation_argv.is_some() {
                    ("inventory", "agent", "verified with matching validation_receipt_id", "inventory.dispositions")
                } else if item.worker_evidence.is_some() {
                    ("inventory", "agent", "verified with matching worker_proof", "inventory.dispositions")
                } else {
                    ("inventory", "agent", "verified or no_defect with evidence", "inventory.dispositions")
                };
                detail["kind"] = kind.into();
                detail["owner"] = owner.into();
                detail["source"] = external.into();
                detail["required_evidence"] = evidence.into();
                detail["next_operation"] = operation.into();
                detail
            } else {
                let kind = if id.starts_with(APPROVED_PLAN_ID_PREFIX) {
                    "approved_plan"
                } else if row.source.is_some() {
                    "pin"
                } else {
                    "checklist"
                };
                let operation = if kind == "pin" || mapped.contains(id.as_str()) {
                    "resolve"
                } else {
                    "plan.continues"
                };
                serde_json::json!({
                    "kind": kind, "owner": "agent", "source": row.source, "requirement": row.text,
                    "required_evidence": "completed requirement and all mapped descendants",
                    "next_operation": operation,
                })
            };
            (id.clone(), detail)
        }).collect()
    }

    pub(super) fn completed_validation_receipts(
        &self,
    ) -> impl Iterator<Item = (&str, &PlanRequirement, &[String], &str)> {
        self.requirements.iter().filter_map(|(id, requirement)| {
            let item = requirement.inventory.as_ref()?;
            let disposition = item.disposition.as_ref()?;
            if requirement.status != StepStatus::Completed
                || requirement.superseded_reason.is_some()
                || disposition.status != InventoryStatus::Verified
            {
                return None;
            }
            Some((
                id.as_str(),
                requirement,
                item.validation_argv.as_deref()?,
                disposition.validation_receipt_id.as_deref()?,
            ))
        })
    }

    /// Inventory rows are independent of the checklist and returned by exact external ID.
    pub fn inventory(&self) -> BTreeMap<&str, serde_json::Value> {
        self.requirements
            .iter()
            .filter_map(|(id, requirement)| {
                let item = requirement.inventory.as_ref()?;
                let external_id = id.strip_prefix(INVENTORY_ID_PREFIX)?;
                Some((external_id, self.render_inventory_row(id, requirement, item)))
            })
            .collect()
    }

    /// Select the rows for a targeted direct receipt before rendering their evidence.
    /// The boolean is true only when at least one real inventory row was omitted.
    pub fn direct_inventory(
        &self,
        required: &BTreeSet<String>,
        dispositions: &BTreeSet<String>,
    ) -> (BTreeMap<&str, serde_json::Value>, bool) {
        // An empty status selection must still recover host delegation coverage.
        if required.is_empty()
            && dispositions.is_empty()
            && self
                .inventory_entries(&format!("{INVENTORY_ID_PREFIX}{DELEGATION_ID_PREFIX}"))
                .next()
                .is_some()
        {
            return (self.inventory(), false);
        }

        let targets =
            required
                .iter()
                .map(|id| self.inventory_entry(id))
                .chain(dispositions.iter().map(|id| {
                    // A qualified name wins only if it denotes an actual inventory row.
                    // Otherwise the request used the prefix as part of its external ID.
                    id.strip_prefix(INVENTORY_ID_PREFIX)
                        .and_then(|external| self.inventory_entry(external))
                        .or_else(|| self.inventory_entry(id))
                }));
        let mut selected = BTreeMap::new();
        for (id, requirement, item) in targets.flatten() {
            selected
                .entry(Self::inventory_external_id(id))
                .or_insert_with(|| self.render_inventory_row(id, requirement, item));
        }
        // The selected rows are distinct members of the full view. Look only
        // for one more inventory row, rather than counting the whole history.
        let omitted = self
            .inventory_entries(INVENTORY_ID_PREFIX)
            .nth(selected.len())
            .is_some();
        (selected, omitted)
    }

    fn inventory_entries<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a PlanRequirement, &'a InventoryItem)> {
        use std::ops::Bound::{Included, Unbounded};
        self.requirements
            .range::<str, _>((Included(prefix), Unbounded))
            .map_while(move |(id, row)| id.starts_with(prefix).then_some((id.as_str(), row)))
            .filter_map(|(id, row)| Some((id, row, row.inventory.as_ref()?)))
    }

    fn inventory_entry(
        &self,
        external_id: &str,
    ) -> Option<(&str, &PlanRequirement, &InventoryItem)> {
        let (id, row) = self
            .requirements
            .get_key_value(&format!("{INVENTORY_ID_PREFIX}{external_id}"))?;
        Some((id.as_str(), row, row.inventory.as_ref()?))
    }

    fn inventory_external_id(id: &str) -> &str {
        // Inventory iterators and lookups only return keys with this prefix.
        &id[INVENTORY_ID_PREFIX.len()..]
    }

    fn render_inventory_row(
        &self,
        id: &str,
        requirement: &PlanRequirement,
        item: &InventoryItem,
    ) -> serde_json::Value {
        let mut row = serde_json::json!({"requirement": requirement.text});
        if let Some(identity) = &item.validation_argv {
            row["validation_argv"] = serde_json::json!(identity);
        }
        if let Some(requirement) = &item.worker_evidence {
            row["worker_evidence"] = serde_json::json!(requirement);
        }
        if let Some(reference) = self.authorized_supersession(id) {
            row["disposition"] = serde_json::json!({
                "status": "superseded", "evidence": requirement.superseded_reason, "source": reference,
            });
        } else if let Some(disposition) = &item.disposition {
            row["disposition"] = serde_json::json!(disposition);
        }
        row
    }

    pub(super) fn existing_inventory_key(requirements: &BTreeMap<String, PlanRequirement>, id: &str) -> Result<String, String> {
        let full = id.strip_prefix(INVENTORY_ID_PREFIX)
            .filter(|_| requirements.get(id).is_some_and(|row| row.inventory.is_some()));
        let external = full.unwrap_or(id);
        if external.is_empty() || external.len() > 128
            || external.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
        {
            return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
        }
        Ok(if full.is_some() { id.to_owned() } else { format!("{INVENTORY_ID_PREFIX}{id}") })
    }

    pub(super) fn reconcile_inventory(
        &mut self, update: InventoryUpdate,
        validated_receipts: &BTreeMap<String, Result<Vec<String>, String>>,
        verified_worker_proofs: &[VerifiedPlanWorkerProof],
    ) -> Result<(), String> {
        fn obligation_id(id: &str) -> Result<String, String> {
            if id.is_empty() || id.len() > 128
                || id.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
            {
                return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
            }
            Ok(format!("{INVENTORY_ID_PREFIX}{id}"))
        }
        fn valid_text(value: &str) -> bool {
            !value.trim().is_empty() && value.len() <= 2048
        }
        if update.required.is_empty() && update.dispositions.is_empty() {
            return Err("inventory requires at least one required entry or disposition; no changes were made".into());
        }
        let mut seen = HashSet::new();
        let mut declared_here = HashSet::new();
        for InventoryEntry { id, requirement, validation_argv, worker_evidence } in update.required {
            if id.starts_with(DELEGATION_ID_PREFIX) {
                return Err("host delegation inventory IDs are registered by the harness; no changes were made".into());
            }
            let key = obligation_id(&id)?;
            if id.starts_with(INVENTORY_ID_PREFIX) && !self.requirements.contains_key(&key) {
                return Err("external inventory IDs must not use the reserved inventory: prefix; no changes were made".into());
            }
            if !valid_text(&requirement) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid requirement for {id:?}; no changes were made"));
            }
            if validation_argv.as_ref().is_some_and(|identity| identity.first().is_none_or(|arg| arg.trim().is_empty())) {
                return Err(format!("inventory ID {id:?} has an invalid validation command; no changes were made"));
            }
            if let Some(worker) = &worker_evidence
                && (validation_argv.is_some() || !valid_text(&worker.criterion_id)
                    || !valid_text(&worker.requirement)
                    || worker.requirement.strip_prefix("inspect:").is_none_or(str::is_empty))
            {
                return Err(format!("inventory ID {id:?} requires a single inspect:path worker policy; no changes were made"));
            }
            if let Some(prior) = self.requirements.get(&key) {
                if prior.inventory.as_ref().is_none_or(|item|
                    item.validation_argv != validation_argv || item.worker_evidence != worker_evidence)
                    || prior.text != requirement {
                    return Err(format!("inventory ID {id:?} already has a different requirement; no changes were made"));
                }
                continue;
            }
            declared_here.insert(key.clone());
            self.requirements.insert(key, PlanRequirement {
                text: requirement,
                status: StepStatus::Pending,
                source: None,
                superseded_reason: None,
                inventory: Some(InventoryItem { validation_argv, worker_evidence, ..Default::default() }),
            });
        }
        seen.clear();
        for InventoryDispositionUpdate { id, status, evidence, validation_receipt_id, worker_proof } in update.dispositions {
            let key = Self::existing_inventory_key(&self.requirements, &id)?;
            if !valid_text(&evidence) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid evidence for {id:?}; no changes were made"));
            }
            let retired = self.authorized_supersession(&key).is_some();
            let Some(requirement) = self.requirements.get_mut(&key) else {
                return Err(format!("unknown inventory ID {id:?}; no changes were made"));
            };
            let Some(item) = requirement.inventory.as_mut().filter(|_| !retired) else {
                return Err(format!("inventory ID {id:?} is not active; no changes were made"));
            };
            if item.native_followup && (status.closes() || requirement.status == StepStatus::Completed) {
                return Err(format!("inventory ID {id:?}: exact native follow-up settlement is owner-managed; no changes were made"));
            }
            let worker_proof = match (&item.worker_evidence, status, worker_proof) {
                (Some(expected), InventoryStatus::Verified, Some(target))
                    if !declared_here.contains(&key) && validation_receipt_id.is_none() =>
                {
                    let proof = verified_worker_proofs.iter()
                        .find(|proof| proof.target == target && expected.matches(proof))
                        .ok_or_else(|| format!("inventory ID {id:?}: the current worker proof does not match the declared criterion; no changes were made"))?;
                    Some(proof.clone())
                }
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect, _) =>
                    return Err(format!("inventory ID {id:?} requires a previously declared, independently checked worker proof to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite worker proof for this criterion or disposition; no changes were made")),
                _ => None,
            };
            match (&item.validation_argv, status, &validation_receipt_id) {
                (Some(expected), InventoryStatus::Verified, Some(call_id)) => {
                    let actual = validated_receipts.get(call_id)
                        .ok_or_else(|| format!("inventory ID {id:?} needs a successful native validation receipt owned by this thread; no changes were made"))?
                        .as_ref().map_err(|reason| format!("inventory ID {id:?}: {reason}; no changes were made"))?;
                    if actual != expected {
                        return Err(format!("inventory ID {id:?}: retained receipt workload does not match the criterion; no changes were made"));
                    }
                }
                (Some(_), InventoryStatus::Verified | InventoryStatus::NoDefect, _) =>
                    return Err(format!("inventory ID {id:?} requires a matched native validation receipt to close; no changes were made")),
                (_, _, Some(_)) =>
                    return Err(format!("inventory ID {id:?} cannot cite a validation receipt for this criterion or disposition; no changes were made")),
                _ => {}
            }
            // Re-observing work can settle a legacy unapproved retirement;
            // it cannot alter an accepted current user decision.
            requirement.superseded_reason = None;
            requirement.status = match status {
                InventoryStatus::Verified | InventoryStatus::NoDefect => StepStatus::Completed,
                InventoryStatus::NotApplicable | InventoryStatus::Blocked | InventoryStatus::Unverified => StepStatus::Pending,
            };
            item.disposition = Some(InventoryDisposition { status, evidence, validation_receipt_id, worker_proof });
        }
        Ok(())
    }
}
