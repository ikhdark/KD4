use super::digest_plan_wire;
use super::PinnedRequirementArg;
use super::PlanInputReference;
use super::PlanLineage;
use super::PlanScopeInputs;
use super::PlanStore;
use super::SCOPE_REDUCTION_QUESTION_PREFIX;
use super::ScopeReduction;
use super::ScopeReductionReceipt;
use super::SupersededStep;
use codex_protocol::models::ResponseItem;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;

const KEEP_SCOPE_LABEL: &str = "Keep original scope";
const APPROVE_REDUCTION_LABEL: &str = "Approve scope reduction";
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

impl PlanScopeInputs {
    pub fn from_history(items: &[ResponseItem]) -> Self {
        Self::scan(items, None)
    }

    pub fn for_turn<'a>(items: impl IntoIterator<Item = &'a ResponseItem>, turn_id: &str) -> Self {
        Self::scan(items, Some(turn_id))
    }

    fn scan<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
        anchor_turn: Option<&str>,
    ) -> Self {
        let mut inputs = Self::default();
        let mut hash = Sha256::new();
        for item in items {
            if matches!(item, ResponseItem::Compaction { .. })
            {
                inputs.compacted = true;
                inputs.reduction = None;
                // Omitted steering must not resurrect a pre-compaction reviewed
                // revision merely because the remaining input hashes match it.
                hash.update(b"compacted_scope_inputs");
                if let Some(id) = item.id() {
                    hash.update((id.len() as u64).to_le_bytes());
                    hash.update(id.as_bytes());
                } else if let Ok(bytes) = serde_json::to_vec(item) {
                    hash.update(Sha256::digest(bytes));
                }
            }
            if let Some(decision) = crate::user_decision::AcceptedUserDecision::from_item(item) {
                let Some(id) = item.id() else { continue };
                inputs.latest = Some(id.to_string());
                hash.update((id.len() as u64).to_le_bytes());
                hash.update(id.as_bytes());
                // Bind interpretation to the originating call and complete question,
                // not only an option label that can recur in unrelated requests.
                if let Ok(bytes) = serde_json::to_vec(&decision) {
                    hash.update(Sha256::digest(bytes));
                }
                inputs.reduction = None;
                if let [question] = decision.questions.as_slice()
                    && question.id.starts_with(SCOPE_REDUCTION_QUESTION_PREFIX)
                    && decision.selected_option_indexes.get(&question.id) == Some(&APPROVE_REDUCTION_INDEX)
                    && decision.answers.get(&question.id).is_some_and(|answer| {
                        matches!(answer.as_slice(), [label] if label == APPROVE_REDUCTION_LABEL)
                    })
                {
                    inputs.reduction = Some(ScopeReductionReceipt {
                        source: PlanInputReference {
                            input_id: id.to_string(),
                            sha256: hex::encode(Sha256::digest(APPROVE_REDUCTION_LABEL.as_bytes())),
                        },
                        question_id: question.id.clone(),
                    });
                }
                for answer in decision.answers.values().flatten() {
                    if !answer.trim().is_empty() {
                        inputs.references.push(PlanInputReference {
                            input_id: id.to_string(),
                            sha256: hex::encode(Sha256::digest(answer.as_bytes())),
                        });
                    }
                }
                continue;
            }
            let ResponseItem::Message { id: Some(id), role, content, .. } = item else {
                continue;
            };
            if role != "user" || !crate::event_mapping::is_user_input_item_id(id) {
                continue;
            }
            inputs.reduction = None;
            inputs.latest = Some(id.to_string());
            if anchor_turn.is_none() {
                inputs.initial_pins.clear();
            }
            hash.update((id.len() as u64).to_le_bytes());
            hash.update(id.as_bytes());
            // Include non-text boundaries too: image-only steering invalidates
            // an interpretation of an earlier instruction.
            // Native user-input identity already establishes source authority.
            // Context-like wording cannot turn accepted user text into host context.
            for (index, part) in content.iter().enumerate() {
                if let codex_protocol::models::ContentItem::InputText { text } = part {
                    let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
                    hash.update(sha256.as_bytes());
                    if !text.trim().is_empty()
                        && !crate::event_mapping::is_image_presentation_wrapper(content, index)
                    {
                        let source = PlanInputReference {
                            input_id: id.to_string(),
                            sha256,
                        };
                        inputs.references.push(source.clone());
                        if anchor_turn.is_none_or(|turn_id| item.turn_id() == Some(turn_id)) {
                            inputs.initial_pins.push(PinnedRequirementArg {
                                text: text.clone(),
                                source: Some(source),
                            });
                        }
                    }
                }
            }
        }
        inputs.history_reference_count = inputs.references.len();
        inputs.revision = hex::encode(hash.finalize());
        inputs
    }

    /// Pins authenticated by the plan owner remain citeable after their source
    /// leaves the model window, but do not become the latest accepted input.
    pub(super) fn include_retained_sources(&mut self, lineage: &PlanLineage) {
        let mut sources = lineage.requirements.values().filter_map(|r| r.source.as_ref()).peekable();
        if sources.peek().is_none() {
            return;
        }
        let retained = {
            let mut seen = self.references.iter().collect::<HashSet<_>>();
            sources.filter(|source| seen.insert(*source)).collect::<Vec<_>>()
        };
        if retained.is_empty() {
            return;
        }
        let mut hash = Sha256::new();
        hash.update(self.revision.as_bytes());
        for source in retained {
            self.references.push(source.clone());
            hash.update((source.input_id.len() as u64).to_le_bytes());
            hash.update(source.input_id.as_bytes());
            hash.update(source.sha256.as_bytes());
        }
        self.revision = hex::encode(hash.finalize());
    }

    /// After compaction, the unresolved requirement itself must own the
    /// exact retained source. A reference on a different row cannot lend it
    /// authority, and native decision answers are not original requests.
    pub fn authenticates_user_request(
        &self,
        source: &PlanInputReference,
        retained: Option<&PlanInputReference>,
    ) -> bool {
        crate::event_mapping::is_user_input_item_id(source.input_id())
            && !source.input_id().starts_with("msg_user_decision_")
            && self.references.iter().position(|reference| reference == source)
                .is_some_and(|index| index < self.history_reference_count || retained == Some(source))
    }

    pub(super) fn permits(&self, reference: &PlanInputReference, reviewed: Option<&str>) -> bool {
        let Some(index) = self.references.iter().position(|candidate| candidate == reference) else {
            return false;
        };
        // A replayed pin might share the ID of a truncated message still in the
        // window. Only a reference observed in history can be implicitly latest.
        // Retained native decisions still require review after any compaction.
        (index < self.history_reference_count
            && self.latest.as_deref() == Some(reference.input_id.as_str())
            && !(self.compacted && reference.input_id.starts_with("msg_user_decision_")))
            || reviewed == Some(self.revision.as_str())
    }

    pub(super) fn latest_source(&self) -> Option<PlanInputReference> {
        self.references[..self.history_reference_count]
            .iter()
            .rev()
            .find(|reference| Some(&reference.input_id) == self.latest.as_ref())
            .cloned()
    }

    pub fn reconciliation_value(&self) -> serde_json::Value {
        let mut result = serde_json::json!({
            "scope_change_refs": self.references,
            "scope_change_reviewed_revision": self.revision,
        });
        if let Some(receipt) = &self.reduction {
            result["scope_reduction_approval"] = serde_json::json!(receipt.source);
        }
        result
    }

    /// Errors prioritize the attempted citation and recent accepted input,
    /// while authentication and the reviewed revision still use the full set.
    pub(super) fn reconciliation(&self, input_id: Option<&str>, sha256: Option<&str>) -> String {
        const MAX_REFERENCES: usize = 24;
        const MAX_REFERENCE_BYTES: usize = 4096;
        let recent = self.references.iter().rev();
        let directly_relevant = |reference: &&PlanInputReference| {
            (input_id.is_some() || sha256.is_some())
                && input_id.is_none_or(|id| id == reference.input_id)
                && sha256.is_none_or(|hash| hash == reference.sha256)
        };
        let mut references = Vec::new();
        let mut retained_bytes = 0;
        for reference in recent.clone().filter(directly_relevant)
            .chain(recent.clone().filter(|reference| {
                input_id == Some(reference.input_id.as_str())
                    || sha256 == Some(reference.sha256.as_str())
                    || self.latest.as_deref() == Some(reference.input_id.as_str())
            }))
            .chain(recent)
        {
            if references.contains(&reference) {
                continue;
            }
            let encoded_bytes = serde_json::json!(reference).to_string().len() + 1;
            if retained_bytes + encoded_bytes <= MAX_REFERENCE_BYTES {
                references.push(reference);
                retained_bytes += encoded_bytes;
            }
            if references.len() == MAX_REFERENCES || retained_bytes == MAX_REFERENCE_BYTES {
                break;
            }
        }
        serde_json::json!({
            "scope_change_refs": references,
            "scope_change_reviewed_revision": self.revision,
            "scope_change_ref_occurrences": self.references.len(),
            "scope_change_refs_partial": references.len() < self.references.len(),
        }).to_string()
    }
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
            "These original obligations will be retired without being performed or verified. All other obligations remain unchanged:\n"
        );
        for (id, text) in &targets {
            // Never send only a preview or secure approval for concealed scope.
            // Quote original user/model text so it cannot imitate the two options.
            let text = serde_json::to_string(text).map_err(|error| error.to_string())?;
            if effect.len().saturating_add(id.len()).saturating_add(text.len()).saturating_add(6) > 12_000 {
                return Err("scope reduction is too large to display in full; narrow the proposed reduction; all other work stays open".into());
            }
            effect.push_str(&format!("\n[{id}] {text}"));
        }
        Ok(RequestUserInputQuestion {
            id: scope_reduction_question_id(expected_revision, &selectors, &targets),
            header: "Change scope".into(),
            question: format!("Should these original obligations be removed from the authorized scope?\n\n{effect}"),
            is_other: false,
            is_secret: false,
            options: Some(vec![
                RequestUserInputQuestionOption {
                    label: KEEP_SCOPE_LABEL.into(),
                    description: "Continue under the existing scope; none of the listed obligations are retired.".into(),
                },
                RequestUserInputQuestionOption {
                    label: APPROVE_REDUCTION_LABEL.into(),
                    description: "Retire exactly the listed obligations without counting them as completed.".into(),
                },
            ]),
        })
    }

    pub(super) fn authorize_scope_changes(
        lineage: &PlanLineage,
        revision: &str,
        superseded: &[SupersededStep],
        instructions: &BTreeMap<String, String>,
        references: &BTreeMap<String, PlanInputReference>,
        inputs: Option<&PlanScopeInputs>,
    ) -> Result<Option<ScopeReduction>, String> {
        if superseded.is_empty() && instructions.is_empty() && references.is_empty() {
            return Ok(None);
        }
        if !instructions.is_empty() {
            return Err("free-form instructions cannot reduce scope; use explicit request_user_input scope_reduction approval; no changes were made".into());
        }
        let refusal = || String::from(
            "scope retirement requires the latest explicit user choice approving the exact current revision and target IDs through request_user_input scope_reduction; no changes were made"
        );
        let selectors: BTreeSet<_> = superseded.iter().map(|entry| entry.step_id.clone()).collect();
        let targets = lineage.reduction_targets(&selectors)?;
        let Some(receipt) = inputs.and_then(|inputs| inputs.reduction.as_ref()) else {
            return Err(refusal());
        };
        if receipt.question_id != scope_reduction_question_id(revision, &selectors, &targets)
            || references.len() != selectors.len()
            || !selectors.iter().all(|id| references.get(id) == Some(&receipt.source))
        {
            return Err(refusal());
        }
        Ok(Some((receipt.clone(), targets)))
    }
}
