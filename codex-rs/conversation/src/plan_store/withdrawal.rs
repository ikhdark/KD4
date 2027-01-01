//! Owns the rule that only the user's own words take open work out of a plan.

use std::collections::BTreeSet;

use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_utils_string::truncate_middle_chars;
use serde::Deserialize;
use serde::Serialize;

use crate::plan_store::PlanLineage;
use crate::plan_store::lineage::mapped_requirement_ids;
use crate::plan_store::repair_rows::quoted_step;
use crate::plan_store::scope::PlanInputReference;
use crate::plan_store::scope::PlanScopeInputs;
use crate::plan_store::scope::Quoted;
use crate::plan_store::withdrawal_order::WithdrawalOrder;

/// KDR recognizes these refusals by their opening words.
const NOT_THE_USERS_WORDS: &str = concat!(
    "Scope reduction not authorized: user_words is in no user message or answer in this context; no changes were made. ",
    "Copy the user's words exactly, including any typing mistakes.",
);
const PART_OF_A_SENTENCE: &str = concat!(
    "Scope reduction not authorized: user_words is only part of a user sentence; no changes were made. ",
    "Copy the whole sentence, from its first word to its final punctuation. A comma or a line break does not end it.",
);
const NOT_AFTER_WORK: &str =
    "Scope reduction not authorized: no message of the user came after this work was added to the plan; no changes were made.";
const IF_NOT_WITHDRAWN: &str = concat!(
    "If the user did not withdraw this work, carry it through continues, or ask the user, ",
    "with request_user_input where it is offered and otherwise in your answer, and quote the reply.",
);
const NO_WORK_NAMED: &str = "withdrawn.step_ids names no step; no changes were made";
const CURRENT_IDS: &str =
    "use IDs from step_ids or unresolved in the latest plan result; no changes were made";
const DELEGATED_WORK: &str =
    "is a task handed to a worker that only the root can end, with agent_control/abandon; no changes were made";
const WITHDRAWN_BY_USER: &str = "Withdrawn by the user";
/// Nobody quoted the user here, so the note only says which message came before.
const DROPPED_AFTER: &str = "Dropped from the plan after your message";
const MESSAGE_CHARS: usize = 400;

/// The work that a call takes out of the plan, and the words in which the user withdrew it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawnWork {
    pub(super) step_ids: Vec<String>,
    /// Optional: the host attaches the user's latest message itself.
    pub(super) user_words: Option<String>,
}

/// Why an obligation is no longer open, with the accepted input that says so.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Withdrawal {
    pub(super) user_words: String,
    pub(super) source: PlanInputReference,
}

/// A withdrawal that the user's words cover, to be recorded with the new checklist.
pub(super) struct AcceptedWithdrawal {
    obligations: BTreeSet<String>,
    withdrawal: Withdrawal,
    /// What was withdrawn, for the user.
    note: String,
}

impl PlanLineage {
    /// The user took this obligation back. It is neither open nor completed.
    pub(super) fn is_withdrawn(&self, id: &str) -> bool {
        self.withdrawn.contains_key(id)
    }

    pub(super) fn accept_withdrawal(
        &self,
        work: &WithdrawnWork,
        plan: Option<&UpdatePlanArgs>,
        inputs: Option<&PlanScopeInputs>,
        order: &WithdrawalOrder,
    ) -> Result<AcceptedWithdrawal, String> {
        if work.step_ids.is_empty() {
            return Err(NO_WORK_NAMED.into());
        }
        let latest = inputs.and_then(|inputs| inputs.latest.as_ref());
        let (source, user_words) = match (&work.user_words, inputs.map(|inputs| &inputs.quoted)) {
            (Some(words), Some(Quoted::Whole(source))) => (source.clone(), words.trim().to_owned()),
            (Some(_), Some(Quoted::Part)) => return Err(format!("{PART_OF_A_SENTENCE} {IF_NOT_WITHDRAWN}")),
            (Some(_), _) => return Err(format!("{NOT_THE_USERS_WORDS} {IF_NOT_WITHDRAWN}")),
            (None, _) => {
                let message = latest.ok_or_else(|| format!("{NOT_AFTER_WORK} {IF_NOT_WITHDRAWN}"))?;
                (message.source.clone(), truncate_middle_chars(message.text.trim(), MESSAGE_CHARS))
            }
        };
        let mapped = mapped_requirement_ids(&self.step_requirements);
        let mut obligations = BTreeSet::new();
        let mut withdrawn = Vec::new();
        for id in &work.step_ids {
            if let Some(step) = plan.into_iter().flat_map(|plan| &plan.plan)
                .find(|step| self.step_id(&step.step) == *id)
            {
                let mut open = self.step_requirements.get(id).into_iter().flatten()
                    .filter(|id| self.requirements.get(*id).is_some_and(|row| !Self::requirement_completed(row)))
                    .peekable();
                // A simultaneous set must not let an already completed row
                // bypass the order check with an empty set of obligations.
                if step.status == StepStatus::Completed || open.peek().is_none() {
                    return Err(format!("step {id} is completed, so nothing of it can be withdrawn; no changes were made"));
                }
                withdrawn.push(quoted_step(&step.step));
                obligations.extend(open.cloned());
            } else if self.is_delegation_row(id) {
                return Err(format!("{id} {DELEGATED_WORK}"));
            } else if let Some(row) = self.orphan(id, &mapped).filter(|row| !row.is_input(id)) {
                withdrawn.push(quoted_step(&row.text));
                obligations.insert(id.clone());
            } else {
                let carriers = self.step_requirements.iter()
                    .filter(|(_, ids)| ids.contains(id))
                    .map(|(step_id, _)| step_id.as_str())
                    .collect::<Vec<_>>();
                return Err(if carriers.is_empty() {
                    format!("withdrawn names {id:?}, which is no open work of this plan; {CURRENT_IDS}")
                } else {
                    format!("withdrawn names {id}, which belongs to steps {}; name those steps instead. No changes were made", carriers.join(", "))
                });
            }
        }
        if let Some(id) = obligations.iter().find(|id| !order.came_after(&source, id)) {
            return Err(format!("{NOT_AFTER_WORK} ({id}) {IF_NOT_WITHDRAWN}"));
        }
        Ok(AcceptedWithdrawal {
            obligations,
            note: format!(
                "{} ({}): {}",
                if work.user_words.is_some() { WITHDRAWN_BY_USER } else { DROPPED_AFTER },
                quoted_step(&user_words), withdrawn.join(", "),
            ),
            withdrawal: Withdrawal { user_words, source },
        })
    }
}

impl AcceptedWithdrawal {
    /// Records it for every named obligation that no step of the new checklist carries.
    /// Returns the explanation that tells the user.
    pub(super) fn record(self, lineage: &mut PlanLineage, explanation: Option<String>) -> String {
        let mapped = mapped_requirement_ids(&lineage.step_requirements);
        let settled = self.obligations.into_iter()
            .filter(|id| !mapped.contains(id.as_str()))
            .collect::<Vec<_>>();
        drop(mapped);
        for id in settled {
            lineage.withdrawn.insert(id, self.withdrawal.clone());
        }
        match explanation.filter(|text| !text.trim().is_empty()) {
            Some(text) => format!("{text}\n{}", self.note),
            None => self.note,
        }
    }
}
