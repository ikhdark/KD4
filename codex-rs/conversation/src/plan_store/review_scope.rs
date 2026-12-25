//! Owns when two lineages describe the same review target.

use std::collections::BTreeSet;

use crate::plan_store::DELEGATION_ID_PREFIX;
use crate::plan_store::INVENTORY_ID_PREFIX;
use crate::plan_store::lineage::PlanLineage;

impl PlanLineage {
    /// Checklist progress and explanations do not change the review target.
    /// New requirements, changed bindings and authorized retirements do.
    pub fn same_review_scope(&self, prior: &Self) -> bool {
        if std::ptr::eq(self, prior) {
            return true;
        }
        self.lineage_gap == prior.lineage_gap
            && self.accepted_supersessions == prior.accepted_supersessions
            && self.requirements.len() == prior.requirements.len()
            && self.requirements.iter().zip(&prior.requirements).all(|((id, row), (old_id, old))| {
                id == old_id && row.text == old.text && row.source == old.source
                    && match (&row.inventory, &old.inventory) {
                        (Some(a), Some(b)) => a.validation_argv == b.validation_argv
                            && a.worker_evidence == b.worker_evidence
                            && a.spawn == b.spawn && a.native_followup == b.native_followup
                            && a.unlaunched == b.unlaunched,
                        (None, None) => true,
                        _ => false,
                    }
            })
    }

    /// These populations describe requirements, not acceptance of the code.
    pub fn review_counts(&self, inherited: &BTreeSet<String>) -> serde_json::Value {
        let mut prior = 0;
        let mut dispatch = 0;
        let mut checks = 0;
        let mut inspections = 0;
        for (id, row) in &self.requirements {
            if inherited.contains(id) {
                prior += 1;
            } else if id.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|name| name.starts_with(DELEGATION_ID_PREFIX)) {
                dispatch += 1;
            } else if let Some(entry) = &row.inventory {
                if entry.validation_argv.is_some() {
                    checks += 1;
                } else if entry.worker_evidence.is_some() {
                    inspections += 1;
                }
            }
        }
        let bound = checks + inspections;
        serde_json::json!({
            "inherited":prior, "current_dispatch":dispatch, "current_evidence_bound":bound,
            "current_evidence_scope":{"check_only":checks, "source_acquisition":inspections},
            "current_declared":self.requirements.len() - prior - dispatch - bound,
        })
    }
}
