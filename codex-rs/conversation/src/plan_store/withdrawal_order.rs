//! Orders accepted inputs and plan obligations without relying on the compacted window or wall time.

use std::collections::HashMap;

use super::PlanInputReference;
use super::PlanLineage;

/// Derived from the same ordered inputs and snapshots on resume. No change to
/// durable plan bytes or revisions. Compaction can omit a middle input while
/// preserving much older ones, so a single latest-input ID is not a fence.
#[derive(Debug, Clone, Default)]
pub(super) struct WithdrawalOrder {
    /// One-based first appearance. Zero means we only know a checkpoint copy.
    inputs: HashMap<String, usize>,
    /// Number of distinct accepted inputs when each obligation first appeared.
    before_work: HashMap<String, usize>,
}

impl WithdrawalOrder {
    pub(super) fn observe_input(&mut self, id: String) {
        let position = self.inputs.len() + 1;
        self.inputs.entry(id).or_insert(position);
    }

    pub(super) fn has_seen(&self, id: &str) -> bool {
        self.inputs.contains_key(id)
    }

    pub(super) fn observe_copy(&mut self, id: &str) {
        if !self.inputs.contains_key(id) {
            self.inputs.insert(id.to_owned(), 0);
        }
    }

    pub(super) fn observe_work(&mut self, lineage: &PlanLineage) {
        // Historical requirements cannot disappear from a valid delta.
        if self.before_work.len() == lineage.requirements.len() {
            return;
        }
        for id in lineage.requirements.keys() {
            if !self.before_work.contains_key(id) {
                self.before_work.insert(id.clone(), self.inputs.len());
            }
        }
    }

    pub(super) fn came_after(&self, source: &PlanInputReference, id: &str) -> bool {
        self.inputs.get(&source.input_id).zip(self.before_work.get(id))
            .is_some_and(|(position, count)| position > count)
    }
}
