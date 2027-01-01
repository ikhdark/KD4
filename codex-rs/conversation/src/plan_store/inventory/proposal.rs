//! Bind a user-cited proposal to ordinary inventory, without granting authority.

use std::collections::HashSet;
use std::ops::Range;

use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::InventoryEntry;
use super::MAX_REQUIREMENT_BYTES;
use crate::plan_store::PlanInputReference;
use crate::plan_store::PlanLineage;
use crate::plan_store::PlanScopeInputs;
use crate::plan_store::PlanToolArgs;
use crate::plan_store::digest_plan_wire;
use crate::plan_store::scope::Quoted;

pub(super) const MISSING_SOURCE: &str = concat!(
    "Proposal needs the previous assistant final answer and a whole sentence from the latest user message this turn. ",
    "If the originals are unavailable, use inventory.required for known work and report the source gap; no changes were made.",
);
const ITEM_NOT_UNIQUE: &str =
    "Quote text unique to one top-level list item or table body row in the previous answer; no changes were made.";
const ITEM_TOO_LONG: &str = concat!(
    "An item with everything nested in it can have 2048. Select the others by position with proposal.only ",
    "and add the parts of this one under your own IDs with inventory.required; no changes were made.",
);
const INVALID_SELECTION: &str =
    "proposal.only must name distinct existing one-based item positions; no changes were made.";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::plan_store) struct ProposalSelection {
    pub(in crate::plan_store) user_words: String,
    item: String,
    only: Option<Vec<usize>>,
}

/// A locator, not an approved-plan row. The full accepted input, including
/// restrictions outside the quote, stays in the plan's existing input pins.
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

    /// Whether items of this answer were registered before.
    pub fn has_proposal_from(&self, answer: &str) -> bool {
        let hash = hex::encode(Sha256::digest(answer.as_bytes()));
        self.requirements.values()
            .filter_map(|row| row.inventory.as_ref()?.proposal.as_ref())
            .any(|source| source.answer_sha256 == hash)
    }
}

impl PlanToolArgs {
    /// Under the ordered history guard, before staging. Only the host can
    /// populate InventoryEntry.proposal. Staging rejects an unbound selection.
    pub fn bind_proposal(
        &mut self,
        inputs: &PlanScopeInputs,
        group: impl FnOnce(&str, &str) -> Option<Vec<Range<usize>>>,
    ) -> Result<(), String> {
        let Some(update) = self.inventory.as_mut() else { return Ok(()) };
        let Some(selection) = &update.proposal else { return Ok(()) };
        let (Some(answer), Quoted::Whole(user)) = (&inputs.prior_answer, &inputs.quoted) else {
            return Err(MISSING_SOURCE.into());
        };
        let rows = (!selection.item.trim().is_empty())
            .then(|| group(&answer.text, &selection.item)).flatten()
            .filter(|rows| !rows.is_empty()).ok_or(ITEM_NOT_UNIQUE)?;
        let total = rows.len();
        let only = selection.only.as_ref().map(|ids| ids.iter().copied().collect::<HashSet<_>>());
        if let (Some(ids), Some(set)) = (&selection.only, &only)
            && (set.is_empty() || ids.len() != set.len() || set.iter().any(|i| !(1..=total).contains(i)))
        {
            return Err(INVALID_SELECTION.into());
        }
        let hash = hex::encode(Sha256::digest(answer.text.as_bytes()));
        let key = digest_plan_wire(&(user, &answer.id, &answer.turn, &hash, rows[0].start));
        let mut line = 1;
        let mut start = 0;
        for (index, range) in rows.into_iter().enumerate() {
            let ordinal = index + 1;
            if only.as_ref().is_some_and(|ids| !ids.contains(&ordinal)) {
                continue;
            }
            line += answer.text.get(start..range.start).ok_or(ITEM_NOT_UNIQUE)?
                .bytes().filter(|b| *b == b'\n').count();
            start = range.start;
            let requirement = answer.text.get(range).ok_or(ITEM_NOT_UNIQUE)?.trim_end().to_owned();
            if requirement.len() > MAX_REQUIREMENT_BYTES {
                return Err(format!("Item {ordinal} of the proposal has {} bytes. {ITEM_TOO_LONG}", requirement.len()));
            }
            update.required.push(InventoryEntry {
                id: format!("proposal-{}-{ordinal}", &key[..16]),
                requirement,
                proposal: Some(ProposalSource {
                    user: user.clone(), answer_id: answer.id.clone(), answer_turn_id: answer.turn.clone(),
                    answer_sha256: hash.clone(), line, ordinal, total,
                }),
            });
        }
        update.proposal = None;
        Ok(())
    }
}
