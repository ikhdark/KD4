//! Owns the user-approved retirement of original obligations.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;

use super::scope::PlanInputReference;
use crate::plan_store::DELEGATION_ID_PREFIX;
use crate::plan_store::INVENTORY_ID_PREFIX;
use crate::plan_store::lineage::PlanLineage;
use crate::plan_store::lineage::mapped_requirement_ids;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use crate::plan_store::PlanStore;
use crate::plan_store::SupersededStep;
use crate::plan_store::digest_plan_wire;
use crate::plan_store::scope::PlanScopeInputs;
use crate::user_decision::USER_DECISION_ITEM_ID_PREFIX;

const RETIREMENT_EFFECT: &str =
    "These original obligations will be retired without being performed or verified. All other obligations remain unchanged:\n";
const RETIREMENT_TOO_LARGE: &str =
    "scope reduction is too large to display in full; narrow the proposed reduction; all other work stays open";
const RETIREMENT_QUESTION: &str =
    "Should these original obligations be removed from the authorized scope?";
const KEEP_SCOPE_OPTION: &str =
    "Continue under the existing scope; none of the listed obligations are retired.";
const RETIRE_OPTION: &str =
    "Retire exactly the listed obligations without counting them as completed.";
const RETIREMENT_NOT_FREE_FORM: &str =
    "free-form instructions cannot reduce scope; use explicit request_user_input scope_reduction approval; no changes were made";
const RETIREMENT_NEEDS_USER_CHOICE: &str =
    "scope retirement requires the latest explicit user choice approving the exact current revision and target IDs through request_user_input scope_reduction; no changes were made";

const MAPPED_RETIREMENT_SELECTION: &str =
    "Select the current checklist step IDs that cover the intended scope.";

pub const SCOPE_REDUCTION_QUESTION_PREFIX: &str = "kd4_scope_reduction_";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopeReductionReceipt {
    pub(super) source: PlanInputReference,
    pub(super) question_id: String,
}

pub(super) type ScopeReduction = (ScopeReductionReceipt, BTreeMap<String, String>);

impl PlanLineage {
    pub(in crate::plan_store) fn authorized_supersession(&self, id: &str) -> Option<&serde_json::Value> {
        let value = self.accepted_supersessions.get(id)?;
        // Legacy free-text input references never proved a structured decision.
        let receipt = ScopeReductionReceipt::deserialize(value).ok()?;
        (receipt.source.input_id.starts_with(USER_DECISION_ITEM_ID_PREFIX)
            && receipt.question_id.strip_prefix(SCOPE_REDUCTION_QUESTION_PREFIX)
                .is_some_and(codex_utils_string::is_sha256_hex))
            .then_some(value)
    }

    pub(in crate::plan_store) fn reduction_targets(
        &self,
        selectors: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, String> {
        if selectors.is_empty() || selectors.len() > 32 {
            return Err("scope reduction requires 1–32 distinct current step or obligation IDs".into());
        }
        let mapped = mapped_requirement_ids(&self.step_requirements);
        let mut targets = BTreeMap::new();
        for selector in selectors {
            if !self.step_requirements.contains_key(selector) && mapped.contains(selector.as_str()) {
                let step_ids = self.step_requirements.iter()
                    .filter_map(|(step_id, ids)| ids.contains(selector).then_some(step_id))
                    .collect::<Vec<_>>();
                return Err(format!(
                    "scope reduction ID {selector:?} is mapped. {MAPPED_RETIREMENT_SELECTION} Carrier step IDs: {}. No changes were made.",
                    serde_json::json!(step_ids),
                ));
            }
            let mut active = false;
            for id in self.step_requirements.get(selector)
                .map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(selector))
            {
                let Some(requirement) = self.requirements.get(id) else { continue };
                if Self::requirement_completed(requirement) || self.authorized_supersession(id).is_some() {
                    continue;
                }
                if id.strip_prefix(INVENTORY_ID_PREFIX).is_some_and(|id| id.starts_with(DELEGATION_ID_PREFIX)) {
                    return Err(format!("host delegation obligation {id:?} must be reconciled by its owner"));
                }
                active = true;
                targets.insert(id.clone(), requirement.text.clone());
            }
            if !active {
                return Err(format!("scope reduction ID {selector:?} has no active original obligations"));
            }
        }
        Ok(targets)
    }
}

const KEEP_SCOPE_LABEL: &str = "Keep original scope";

pub(super) const APPROVE_REDUCTION_LABEL: &str = "Approve scope reduction";

pub const APPROVE_REDUCTION_INDEX: u32 = 1;

fn scope_reduction_question_id(
    revision: &str,
    selectors: &BTreeSet<String>,
    targets: &BTreeMap<String, String>,
) -> String {
    format!("{SCOPE_REDUCTION_QUESTION_PREFIX}{}", digest_plan_wire(&(
        "explicit_scope_reduction_v1", revision, selectors, targets,
    )))
}

impl PlanStore {
    /// Have the owner render the actual original requirements to be retired.
    /// This is a proposal only; publishing the question never changes scope.
    pub async fn scope_reduction_question(
        &self,
        expected_revision: &str,
        target_ids: Vec<String>,
    ) -> Result<RequestUserInputQuestion, String> {
        let current = self.current.lock().await;
        if current.plan.is_none() || current.revision() != expected_revision {
            return Err(format!("scope reduction requires the exact current plan revision {}; no changes were made", current.revision()));
        }
        let count = target_ids.len();
        let selectors: BTreeSet<_> = target_ids.into_iter().collect();
        if selectors.len() != count {
            return Err("scope reduction IDs must be distinct".into());
        }
        let targets = current.lineage.reduction_targets(&selectors)?;
        for step in current.plan.iter().flat_map(|plan| &plan.plan) {
            let id = current.lineage.step_id(&step.step);
            if selectors.contains(&id) && step.status == codex_protocol::plan_tool::StepStatus::Completed {
                return Err(format!("completed step {id:?} cannot be retired; reconcile its original obligations first"));
            }
            if !selectors.contains(&id)
                && current.lineage.step_requirements.get(&id).is_some_and(|ids|
                    ids.iter().any(|target| targets.contains_key(target)))
            {
                return Err(format!("step {id:?} still carries an obligation selected for retirement; reconcile the shared scope first"));
            }
        }
        let mut effect = String::from(
            RETIREMENT_EFFECT
        );
        for (id, text) in &targets {
            // Never send only a preview or secure approval for concealed scope.
            // Quote original user/model text so it cannot imitate the two options.
            let text = serde_json::to_string(text).map_err(|error| error.to_string())?;
            if effect.len().saturating_add(id.len()).saturating_add(text.len()).saturating_add(6) > 12_000 {
                return Err(RETIREMENT_TOO_LARGE.into());
            }
            effect.push_str(&format!("\n[{id}] {text}"));
        }
        Ok(RequestUserInputQuestion {
            id: scope_reduction_question_id(expected_revision, &selectors, &targets),
            header: "Change scope".into(),
            question: format!("{RETIREMENT_QUESTION}\n\n{effect}"),
            is_other: false,
            is_secret: false,
            options: Some(vec![
                RequestUserInputQuestionOption {
                    label: KEEP_SCOPE_LABEL.into(),
                    description: KEEP_SCOPE_OPTION.into(),
                },
                RequestUserInputQuestionOption {
                    label: APPROVE_REDUCTION_LABEL.into(),
                    description: RETIRE_OPTION.into(),
                },
            ]),
        })
    }

    pub(in crate::plan_store) fn authorize_scope_changes(
        lineage: &PlanLineage,
        revision: &str,
        superseded: &[SupersededStep],
        instructions: &BTreeMap<String, String>,
        references: &BTreeMap<String, PlanInputReference>,
        approval: Option<&PlanInputReference>,
        inputs: Option<&PlanScopeInputs>,
    ) -> Result<Option<ScopeReduction>, String> {
        if superseded.is_empty() && instructions.is_empty() && references.is_empty() && approval.is_none() {
            return Ok(None);
        }
        if !instructions.is_empty() {
            return Err(RETIREMENT_NOT_FREE_FORM.into());
        }
        let selectors: BTreeSet<_> = superseded.iter().map(|entry| entry.step_id.clone()).collect();
        let targets = lineage.reduction_targets(&selectors)?;
        let receipt = inputs.and_then(|inputs| inputs.reduction.as_ref())
            .ok_or(RETIREMENT_NEEDS_USER_CHOICE)?;
        let cites_receipt = match (approval, references.is_empty()) {
            (Some(reference), true) => reference == &receipt.source,
            (Some(_), false) => false,
            (None, _) => references.len() == selectors.len()
                && selectors.iter().all(|id| references.get(id) == Some(&receipt.source)),
        };
        if !cites_receipt
            || receipt.question_id != scope_reduction_question_id(revision, &selectors, &targets)
        {
            return Err(RETIREMENT_NEEDS_USER_CHOICE.into());
        }
        Ok(Some((receipt.clone(), targets)))
    }
}
