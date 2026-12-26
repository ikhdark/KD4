//! The authenticated input references of a plan update.

use super::PlanLineage;
use super::SCOPE_REDUCTION_QUESTION_PREFIX;
use super::ScopeReductionReceipt;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashSet;
use serde::Deserialize;
use serde::Serialize;
use crate::plan_store::scope_reduction::APPROVE_REDUCTION_INDEX;
use crate::plan_store::scope_reduction::APPROVE_REDUCTION_LABEL;
use crate::user_decision::USER_DECISION_ITEM_ID_PREFIX;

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
            && !source.input_id().starts_with(USER_DECISION_ITEM_ID_PREFIX)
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
            && !(self.compacted && reference.input_id.starts_with(USER_DECISION_ITEM_ID_PREFIX)))
            || reviewed == Some(self.revision.as_str())
    }

    pub(super) fn latest_source(&self) -> Option<PlanInputReference> {
        self.references[..self.history_reference_count]
            .iter()
            .rev()
            .find(|reference| Some(&reference.input_id) == self.latest.as_ref())
            .cloned()
    }

    pub fn reconciliation_value(&self, proposed_decision_id: Option<&str>) -> serde_json::Value {
        let mut result = serde_json::json!({
            "scope_change_refs": self.references,
            "scope_change_reviewed_revision": self.revision,
        });
        if let Some(receipt) = &self.reduction
            && proposed_decision_id == Some(receipt.source.input_id())
        {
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanInputReference {
    pub(super) input_id: String,
    pub(super) sha256: String,
}

impl PlanInputReference {
    pub fn input_id(&self) -> &str {
        &self.input_id
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedRequirementArg {
    pub(super) text: String,
    /// Omission binds to the latest authentic user text, not model prose.
    pub(super) source: Option<PlanInputReference>,
}

/// Reconstructed only for pinning or a structural scope retirement. Never populated from
/// model arguments, rendered context, tool output, or inter-agent messages.
/// Native clarification receipts use their own host-assigned history identity.
#[derive(Debug, Default)]
pub struct PlanScopeInputs {
    latest: Option<String>,
    references: Vec<PlanInputReference>,
    history_reference_count: usize,
    revision: String,
    compacted: bool,
    pub(super) initial_pins: Vec<PinnedRequirementArg>,
    pub(super) reduction: Option<ScopeReductionReceipt>,
}
