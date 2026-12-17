use crate::FunctionCallError;
use crate::safety::SafetyCheck;
use crate::safety::assess_patch_safety;
use crate::session::turn_context::TurnContext;
use crate::tools::sandboxing::ExecApprovalRequirement;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::FileSystemSandboxPolicy;
use codex_utils_path_uri::LegacyAppPathString;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug)]
pub(crate) struct ApplyPatchRuntimeInvocation {
    pub(crate) action: ApplyPatchAction,
    pub(crate) auto_approved: bool,
    pub(crate) exec_approval_requirement: ExecApprovalRequirement,
}

pub(crate) fn assess_apply_patch(
    turn_context: &TurnContext,
    file_system_sandbox_policy: &FileSystemSandboxPolicy,
    action: ApplyPatchAction,
) -> Result<ApplyPatchRuntimeInvocation, FunctionCallError> {
    match assess_patch_safety(
        &action,
        turn_context.approval_policy.value(),
        &turn_context.permission_profile(),
        file_system_sandbox_policy,
        &action.cwd,
    ) {
        SafetyCheck::AutoApprove => {
            Ok(ApplyPatchRuntimeInvocation {
                action,
                auto_approved: true,
                exec_approval_requirement: ExecApprovalRequirement::Skip {
                    bypass_sandbox: false,
                    proposed_execpolicy_amendment: None,
                },
            })
        }
        SafetyCheck::AskUser => {
            // Delegate the approval prompt (including cached approvals) to the
            // tool runtime, consistent with how shell/unified_exec approvals
            // are orchestrator-driven.
            Ok(ApplyPatchRuntimeInvocation {
                action,
                auto_approved: false,
                exec_approval_requirement: ExecApprovalRequirement::NeedsApproval {
                    reason: None,
                    proposed_execpolicy_amendment: None,
                },
            })
        }
        SafetyCheck::Reject { reason } => Err(FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::PermissionDenied,
                format!("patch rejected: {reason}"),
            ),
        )),
    }
}

pub(crate) fn convert_apply_patch_to_protocol(
    action: &ApplyPatchAction,
) -> HashMap<PathBuf, FileChange> {
    let mut result = HashMap::with_capacity(action.changes().len());
    for (path, change) in action.changes() {
        let protocol_change = match change {
            // Add File replaces an existing file. Approval and history show the
            // verified content it displaces; application refuses if that changed.
            ApplyPatchFileChange::Add { content, .. } => match action.destination_preimage(path) {
                Some(existing) => {
                    let mut config = similar::TextDiff::configure();
                    // Same bound and threshold as large update previews: it
                    // limits the search, and a timeout yields a coarser but
                    // complete edit script holding every displaced and new byte.
                    if existing.len().saturating_add(content.len()) >= 256 * 1024 {
                        config.timeout(std::time::Duration::from_millis(100));
                    }
                    FileChange::Update {
                        unified_diff: config
                            .diff_lines(existing, content.as_str())
                            .unified_diff()
                            .context_radius(1)
                            .to_string(),
                        move_path: None,
                        move_path_uri: None,
                    }
                }
                None => FileChange::Add {
                    content: content.clone(),
                },
            },
            ApplyPatchFileChange::Delete { content } => FileChange::Delete {
                content: content.clone(),
            },
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content: _new_content,
            } => {
                let display_path = move_path.as_ref().map(codex_utils_path_uri::PathUri::to_path_buf);
                let move_path_uri = move_path
                    .as_ref()
                    .zip(display_path.as_deref())
                    .filter(|(uri, display)| {
                        LegacyAppPathString::from_path(display)
                            .to_inferred_path_uri()
                            .as_ref()
                            != Some(*uri)
                    })
                    .map(|(uri, _)| uri.clone());
                FileChange::Update {
                    unified_diff: unified_diff.clone(),
                    move_path: display_path,
                    move_path_uri,
                }
            }
        };
        // TODO(anp): Carry PathUri through patch protocol events once app-server and rollout
        // compatibility no longer require path-flavored strings.
        result.insert(path.to_path_buf(), protocol_change);
    }
    result
}
