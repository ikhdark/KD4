//! Inventory rows: identity and disposition admission.

mod finding;
pub(super) mod proposal;
mod views;

use super::DELEGATION_ID_PREFIX;
use super::InventoryStatus;
use super::PlanLineage;
use super::PlanRequirement;
use codex_protocol::plan_tool::StepStatus;
use std::collections::BTreeMap;
use std::collections::HashSet;
use serde::Deserialize;
use serde::Serialize;
use super::coverage::PlanSpawnBinding;

/// Of one requirement or of the evidence for its disposition.
const MAX_REQUIREMENT_BYTES: usize = 2048;
const EMPTY_INVENTORY: &str =
    "inventory requires at least one required entry, finding or disposition; no changes were made";

impl PlanRequirement {
    /// Apply an admitted disposition without changing its evidence or owner.
    /// The caller has already excluded withdrawn rows.
    pub(super) fn record_inventory_disposition(
        &mut self,
        disposition: InventoryDisposition,
        parent_delegation_report: bool,
    ) {
        if let Some(item) = &mut self.inventory {
            self.status = if disposition.status.closes() {
                StepStatus::Completed
            } else {
                StepStatus::Pending
            };
            item.disposition = Some(disposition);
            item.parent_delegation_report = parent_delegation_report;
        }
    }
}

impl PlanLineage {
    pub fn native_followup_refusal(id: &str) -> String {
        format!("inventory ID {id:?}: exact native follow-up settlement is owner-managed; no changes were made")
    }

    /// Delegation rows settle through their own receipts, never through `resolve`.
    pub fn is_delegation_row(&self, id: &str) -> bool {
        let row = id.strip_prefix(INVENTORY_ID_PREFIX).unwrap_or(id);
        row.starts_with(DELEGATION_ID_PREFIX)
            && self.requirements.get(&format!("{INVENTORY_ID_PREFIX}{row}")).is_some_and(|r| r.inventory.is_some())
    }

    pub fn delegation_ids(unresolved: &[String]) -> Vec<&str> {
        unresolved.iter().filter_map(|id| id.strip_prefix(INVENTORY_ID_PREFIX))
            .filter(|id| id.starts_with(DELEGATION_ID_PREFIX)).collect()
    }

    /// A qualified name wins only if it denotes an actual inventory row.
    /// Otherwise the request used the prefix as part of its external ID.
    pub(super) fn existing_inventory_key(requirements: &BTreeMap<String, PlanRequirement>, id: &str) -> Result<String, String> {
        let external = id.strip_prefix(INVENTORY_ID_PREFIX)
            .filter(|_| requirements.get(id).is_some_and(|row| row.inventory.is_some()))
            .unwrap_or(id);
        Self::inventory_key(external)
    }

    fn inventory_key(external: &str) -> Result<String, String> {
        if external.is_empty() || external.len() > 128
            || external.chars().any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '[' | ']'))
        {
            return Err("inventory IDs must be 1–128 bytes without whitespace, controls or brackets; no changes were made".into());
        }
        Ok(format!("{INVENTORY_ID_PREFIX}{external}"))
    }

    pub(super) fn reconcile_inventory(
        &mut self, update: InventoryUpdate,
    ) -> Result<(), String> {
        fn valid_text(value: &str) -> bool {
            !value.trim().is_empty() && value.len() <= MAX_REQUIREMENT_BYTES
        }
        if update.proposal.is_some() {
            return Err(proposal::MISSING_SOURCE.into());
        }
        if !update.findings.is_empty() && !update.findings_bound {
            return Err(finding::UNBOUND.into());
        }
        if update.required.is_empty() && update.dispositions.is_empty() && update.findings.is_empty() {
            return Err(EMPTY_INVENTORY.into());
        }
        let mut seen = HashSet::new();
        for InventoryEntry { id, requirement, proposal } in update.required {
            if id.starts_with(DELEGATION_ID_PREFIX) {
                return Err("host delegation inventory IDs are registered by the harness; no changes were made".into());
            }
            let key = Self::inventory_key(&id)?;
            if id.starts_with(INVENTORY_ID_PREFIX) && !self.requirements.contains_key(&key) {
                return Err("external inventory IDs must not use the reserved inventory: prefix; no changes were made".into());
            }
            if !valid_text(&requirement) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid requirement for {id:?}; no changes were made"));
            }
            if let Some(prior) = self.requirements.get(&key) {
                if prior.inventory.is_none() || prior.text != requirement
                    || (proposal.is_some() && prior.inventory.as_ref().and_then(|i| i.proposal.as_ref()) != proposal.as_ref())
                {
                    return Err(format!("inventory ID {id:?} already has a different requirement; no changes were made"));
                }
                continue;
            }
            self.requirements.insert(key, PlanRequirement {
                text: requirement,
                status: StepStatus::Pending,
                source: None,
                inventory: Some(InventoryItem { proposal, ..Default::default() }),
            });
        }
        self.attach_findings(update.findings)?;
        seen.clear();
        for InventoryDispositionUpdate { id, status, evidence } in update.dispositions {
            let key = Self::existing_inventory_key(&self.requirements, &id)?;
            if !valid_text(&evidence) || !seen.insert(key.clone()) {
                return Err(format!("duplicate inventory ID or invalid evidence for {id:?}; no changes were made"));
            }
            let withdrawn = self.is_withdrawn(&key);
            let Some(requirement) = self.requirements.get_mut(&key) else {
                return Err(format!("unknown inventory ID {id:?}; no changes were made"));
            };
            let Some(item) = requirement.inventory.as_ref().filter(|_| !withdrawn) else {
                return Err(format!("inventory ID {id:?} is not active; no changes were made"));
            };
            if item.native_followup && (status.closes() || requirement.status == StepStatus::Completed) {
                return Err(Self::native_followup_refusal(&id));
            }
            let parent_delegation_report = !item.native_followup
                && key.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|id| id.starts_with(DELEGATION_ID_PREFIX));
            requirement.record_inventory_disposition(InventoryDisposition { status, evidence }, parent_delegation_report);
        }
        Ok(())
    }
}

pub(super) use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InventoryItem {
    // The typed follow-up owner, not model-supplied inventory evidence,
    // settles this row. Persist before accepting the mailbox side effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) native_followup: bool,
    /// Set only by the dispatch owner, never by an inventory disposition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) unlaunched: bool,
    /// Distinguish a parent's reconciliation from native delivery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) parent_delegation_report: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) spawn: Option<PlanSpawnBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) proposal: Option<proposal::ProposalSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) finding: Option<finding::FindingSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) disposition: Option<InventoryDisposition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryDisposition {
    pub(super) status: InventoryStatus,
    pub(super) evidence: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) proposal: Option<proposal::ProposalSelection>,
    #[serde(default)]
    pub(super) required: Vec<InventoryEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) findings: Vec<finding::FindingSelection>,
    #[serde(skip)]
    findings_bound: bool,
    #[serde(default)]
    pub(super) dispositions: Vec<InventoryDispositionUpdate>,
}

impl InventoryUpdate {
    pub(super) fn adds_requirements(&self) -> bool {
        self.proposal.is_some() || !self.required.is_empty()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryEntry {
    pub(super) id: String,
    requirement: String,
    #[serde(skip)]
    proposal: Option<proposal::ProposalSource>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InventoryDispositionUpdate {
    pub(super) id: String,
    pub(super) status: InventoryStatus,
    evidence: String,
}
