//! Determine whether a held answer still addresses the same requirements.

use crate::plan_store::lineage::PlanLineage;

impl PlanLineage {
    /// Checklist progress and explanations do not change the delivery scope.
    /// New requirements, changed bindings and authorized retirements do.
    pub fn same_delivery_scope(&self, prior: &Self) -> bool {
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
}
