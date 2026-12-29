//! Owns whether a patch may be applied without asking.

use codex_apply_patch::ApplyPatchAction;
use codex_protocol::protocol::AskForApproval;

#[derive(Debug, PartialEq)]
pub enum SafetyCheck {
    AutoApprove,
    AskUser,
    Reject {
        reason: String,
    },
}

pub fn assess_patch_safety(action: &ApplyPatchAction, policy: AskForApproval) -> SafetyCheck {
    if action.is_empty() {
        return SafetyCheck::Reject {
            reason: "empty patch".to_string(),
        };
    }

    match policy {
        AskForApproval::Never | AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            SafetyCheck::AutoApprove
        }
        // UnlessTrusted only auto-approves known read-only commands, and a patch
        // changes files.
        AskForApproval::UnlessTrusted => SafetyCheck::AskUser,
    }
}
