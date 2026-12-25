//! Owns the receipt types of an authoritative wait.

use serde::Serialize;
use serde_json::Value;

// PascalCase serialization is part of the existing wait identity digest.
// The public signal uses lowercase labels instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) enum AuthoritativeWaitDisposition {
    Blocked,
    Terminal,
}

impl AuthoritativeWaitDisposition {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Terminal => "terminal",
        }
    }

    pub(super) fn from_proof(proof: &Value) -> Option<Self> {
        let value = proof.get("disposition")?.as_str()?;
        [Self::Blocked, Self::Terminal]
            .into_iter()
            .find(|disposition| disposition.as_str() == value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitOwnerAdapter {
    MultiAgentV2,
    CodeModeCell,
    ArtifactHandoff,
    AgentReceipt,
    CodeModeDelivery,
}

impl WaitOwnerAdapter {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MultiAgentV2 => "multi_agent_v2",
            Self::CodeModeCell => "code_mode_cell",
            Self::ArtifactHandoff => "artifact_handoff",
            Self::AgentReceipt => "agent_receipt",
            Self::CodeModeDelivery => "code_mode_delivery",
        }
    }

    pub(super) fn is_dependency(self) -> bool {
        match self {
            Self::MultiAgentV2 | Self::CodeModeCell => true,
            Self::ArtifactHandoff | Self::AgentReceipt | Self::CodeModeDelivery => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AuthoritativeWaitObservation {
    pub(super) disposition: AuthoritativeWaitDisposition,
    pub(super) identity: String,
    pub(super) owner: String,
    pub(super) state_revision: String,
    pub(super) action_identity: String,
    pub(super) result: AuthoritativeWaitOwnerResult,
    pub(super) assignment_ids: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthoritativeWaitOwnerResult {
    pub(crate) source_call_id: Option<String>,
    pub(crate) adapter: WaitOwnerAdapter,
    pub(crate) value: Value,
    pub(crate) surfaceable_message: Option<String>,
    // Set only by Code Mode's native media-aware delivery owner.
    pub(crate) surfaceable_text_tokens: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthoritativeWaitResolution {
    Blocked(AuthoritativeWaitOwnerResult),
    Terminal(AuthoritativeWaitOwnerResult),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BlockedWaitGuard {
    pub(crate) owner: String,
    pub(crate) state_revision: String,
    pub(crate) assignment_ids: Vec<String>,
}
