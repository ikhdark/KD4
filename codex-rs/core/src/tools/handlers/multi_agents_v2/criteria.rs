//! Owns the acceptance criterion a caller supplies to spawn or correct an assignment.

use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::CriterionEvidencePolicy;
use codex_agent_task_store::CriterionEvidenceRequirement;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CriterionArgs {
    id: String,
    text: String,
    /// Absent means that the worker reports the result with its evidence.
    #[serde(default)]
    evidence_policy: EvidencePolicyArgs,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidencePolicyArgs {
    kind: CriterionEvidenceRequirement,
    #[serde(default)]
    required_evidence: Option<String>,
}

impl CriterionArgs {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }
}

impl From<CriterionArgs> for AcceptanceCriterion {
    fn from(args: CriterionArgs) -> Self {
        Self {
            id: args.id,
            text: args.text,
            evidence_policy: CriterionEvidencePolicy {
                kind: args.evidence_policy.kind,
                required_evidence: args.evidence_policy.required_evidence,
            },
        }
    }
}
