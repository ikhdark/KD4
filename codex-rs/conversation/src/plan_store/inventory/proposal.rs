//! The recorded origin of an inventory item that earlier versions took from a cited answer.

use serde::Deserialize;
use serde::Serialize;

use crate::plan_store::PlanInputReference;
use crate::plan_store::PlanLineage;

/// A locator, not an approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::plan_store) struct ProposalSource {
    user: PlanInputReference,
    answer_id: String,
    answer_turn_id: String,
    answer_sha256: String,
    line: usize,
    ordinal: usize,
    total: usize,
}

impl PlanLineage {
    pub fn proposal_source(&self, id: &str) -> Option<&impl Serialize> {
        self.requirements.get(id)?.inventory.as_ref()?.proposal.as_ref()
    }
}