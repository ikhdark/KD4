//! Owns the revisions one request is compared against.

use sha2::Digest;
use sha2::Sha256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SamplingRequestBaselines {
    pub(super) mutation_revision: u64,
    pub(super) attributed_mutation_revision: u64,
    pub(super) command_mutation_intent_revision: u64,
    pub(super) plan_revision: u64,
    pub(super) plan_progress_revision: Option<String>,
    pub(super) input_revision: u64,
    pub(super) instruction_revision: u64,
    pub(super) tool_exposure_revision: u64,
    pub(super) evidence_fingerprint: String,
}

pub(super) fn dispatch_revision_key(mutation: u64, plan: u64, input: u64, tool_exposure: u64) -> String {
    format!("mutation={mutation};plan={plan};input={input};tool_exposure={tool_exposure}")
}

impl SamplingRequestBaselines {
    pub(crate) fn set_attributed_mutation_revision(&mut self, revision: u64) {
        self.attributed_mutation_revision = revision;
    }

    pub(crate) fn has_patch_effect(&self, settled: &SamplingRequestSettledState) -> bool {
        self.attributed_mutation_revision != settled.attributed_mutation_revision
    }

    pub(crate) fn set_command_mutation_intent_revision(&mut self, revision: u64) {
        self.command_mutation_intent_revision = revision;
    }

    pub(crate) fn same_draft_scope(&self, other: &Self) -> bool {
        self.mutation_revision == other.mutation_revision
            && self.attributed_mutation_revision == other.attributed_mutation_revision
            && self.command_mutation_intent_revision == other.command_mutation_intent_revision
            && self.input_revision == other.input_revision
            && self.instruction_revision == other.instruction_revision
            && self.tool_exposure_revision == other.tool_exposure_revision
    }

    pub(super) fn revision_key(&self) -> String {
        dispatch_revision_key(
            self.mutation_revision,
            self.plan_revision,
            self.input_revision,
            self.tool_exposure_revision,
        )
    }

    pub(crate) fn relevant_state_fingerprint(&self) -> String {
        // Authority revisions govern admission; observed evidence governs the
        // next decision too. Do not confuse this semantic identity with an
        // exact provider-request digest.
        let state = format!(
            "v2;{};evidence={}",
            self.revision_key(),
            self.evidence_fingerprint,
        );
        hex::encode(Sha256::digest(state.as_bytes()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SamplingRequestSettledState {
    pub(crate) mutation_revision: u64,
    pub(crate) attributed_mutation_revision: u64,
    pub(crate) command_mutation_intent_revision: u64,
    pub(crate) tool_exposure_revision: u64,
}
