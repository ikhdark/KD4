//! Bind a root-selected inventory item to an individual claim, not a verdict.

use std::collections::BTreeMap;
use std::collections::HashSet;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::LocalAgentTaskStore;
use serde::Deserialize;
use serde::Serialize;

use super::InventoryUpdate;
use super::PlanLineage;

pub(super) const UNBOUND: &str =
    "Only the root can bind findings from accessible sealed attempts; no changes were made.";
const BAD_QUOTE: &str =
    "Quote a unique nonblank fragment of this criterion's evidence (up to 2048 UTF-8 bytes); no changes were made.";
const BAD_TARGET: &str =
    "Each finding needs a distinct active, non-delegation inventory ID; no changes were made.";
const REBIND: &str =
    "This inventory ID already names a different finding. Use a separate ID; no changes were made.";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::plan_store) struct FindingSelection {
    pub(in crate::plan_store) id: String,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    criterion_id: String,
    quote: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::plan_store) struct FindingSource {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    criterion_id: String,
    quote: String,
}

impl InventoryUpdate {
    /// Exact seals remain valid locators across correction attempts. They do
    /// not establish that the quoted evidence is current or the work is done.
    pub async fn bind_findings(&mut self, store: &LocalAgentTaskStore, root: &str) -> Result<(), String> {
        let mut groups = BTreeMap::new();
        for row in &self.findings {
            groups.entry((row.assignment_id, row.attempt_id)).or_insert_with(Vec::new).push(row);
        }
        for ((assignment, attempt), rows) in groups {
            let (_, receipt) = store.get_agent_attempt_in_root(root, assignment, attempt).await
                .map_err(|_| UNBOUND)?;
            let receipt = receipt.ok_or(UNBOUND)?;
            for row in rows {
                if !receipt.has_finding(&row.criterion_id, &row.quote) {
                    return Err(format!("inventory ID {:?}: {BAD_QUOTE}", row.id));
                }
            }
        }
        self.findings_bound = true;
        Ok(())
    }
}

impl PlanLineage {
    pub(super) fn attach_findings(&mut self, findings: Vec<FindingSelection>) -> Result<(), String> {
        let mut seen = HashSet::new();
        for FindingSelection { id, assignment_id, attempt_id, criterion_id, quote } in findings {
            let key = Self::existing_inventory_key(&self.requirements, &id)?;
            if self.is_withdrawn(&key) || self.is_delegation_row(&key) || !seen.insert(key.clone()) {
                return Err(BAD_TARGET.into());
            }
            let item = self.requirements.get_mut(&key)
                .and_then(|row| row.inventory.as_mut()).ok_or(BAD_TARGET)?;
            let source = FindingSource { assignment_id, attempt_id, criterion_id, quote };
            if item.finding.as_ref().is_some_and(|prior| prior != &source) {
                return Err(REBIND.into());
            }
            item.finding = Some(source);
        }
        Ok(())
    }
}
