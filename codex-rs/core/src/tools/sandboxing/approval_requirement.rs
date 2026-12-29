//! Owns whether a command needs approval under the current policy.

use std::fmt::Debug;

use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::protocol::AskForApproval;

const PROMPT_CONFLICT_REASON: &str =
    "approval required by policy, but AskForApproval is set to Never";

const REJECT_SANDBOX_APPROVAL_REASON: &str =
    "approval required by policy, but AskForApproval::Granular.sandbox_approval is false";

const REJECT_RULES_APPROVAL_REASON: &str =
    "approval required by policy rule, but AskForApproval::Granular.rules is false";

/// Whether an already-required prompt may be shown. This never grants approval.
pub(crate) enum ApprovalPrompt {
    Rule,
    Sandbox,
}

impl ApprovalPrompt {
    pub(crate) fn rejection_reason(self, policy: AskForApproval) -> Option<&'static str> {
        match policy {
            AskForApproval::Never => Some(PROMPT_CONFLICT_REASON),
            AskForApproval::OnRequest | AskForApproval::UnlessTrusted => None,
            AskForApproval::Granular(config) => match self {
                Self::Rule => (!config.allows_rules_approval()).then_some(REJECT_RULES_APPROVAL_REASON),
                Self::Sandbox => {
                    (!config.allows_sandbox_approval()).then_some(REJECT_SANDBOX_APPROVAL_REASON)
                }
            },
        }
    }
}

// Specifies what tool orchestrator should do with a given tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExecApprovalRequirement {
    /// No approval required for this tool call.
    Skip {
        /// A rule allows every command segment, so none rests on the read-only
        /// heuristic that is proven again before launch.
        explicitly_allowed: bool,
        /// Retained as part of the authorization envelope, even without a prompt.
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    },
    /// Approval required for this tool call.
    NeedsApproval {
        reason: Option<String>,
        /// Proposed execpolicy amendment to skip future approvals for similar commands
        /// See core/src/exec_policy/amendments.rs for how proposed_execpolicy_amendment is derived.
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
    },
    /// Execution forbidden for this tool call.
    Forbidden { reason: String, source: &'static str },
    /// The classifier itself failed; no policy decision or execution occurred.
    ClassificationFailed { reason: String },
}

impl ExecApprovalRequirement {
    pub fn proposed_execpolicy_amendment(&self) -> Option<&ExecPolicyAmendment> {
        match self {
            Self::NeedsApproval {
                proposed_execpolicy_amendment,
                ..
            }
            | Self::Skip {
                proposed_execpolicy_amendment,
                ..
            } => proposed_execpolicy_amendment.as_ref(),
            Self::Forbidden { .. } | Self::ClassificationFailed { .. } => None,
        }
    }
}

pub(crate) fn same_exec_authorization_envelope(
    original: &ExecApprovalRequirement,
    canonical: &ExecApprovalRequirement,
) -> bool {
    // Fail closed on every policy-visible detail, including approval reasons and proposed policy
    // amendments. The canonical target is an internal compatibility check only; the original
    // PowerShell requirement remains the one consumed by the execution path.
    original == canonical
}
