//! Owns waiting for the workspace lease a patch runs under.

use std::path::PathBuf;
use std::sync::Arc;

use codex_apply_patch::Hunk;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::workspace_operation_gate::AdmissionRefusal;
use crate::workspace_operation_gate::OperationClaim;

const RESPECT_PATCH_CANCELLATION: &str =
    "Respect the cancellation; do not reissue the patch automatically.";
const RESUBMIT_KEPT_PATCH: &str = concat!(
    "The patch was kept as submitted, with any amendments. Submit its Retry Patch header without amendments; do not send the patch again or reread its files first. ",
    "It is verified against the files as they are then. Other edits need not wait for it.",
);
const RESUBMIT_UNCHANGED_PATCH: &str =
    "Submit the same patch again, under a new Operation ID if it declared one. Nothing was verified, so its files need not be reread first.";

fn patch_admission_refused(refusal: AdmissionRefusal) -> FunctionCallError {
    FunctionCallError::structured(refusal.into_failure(not_patched))
}

fn not_patched(reason: &str) -> String {
    format!("apply_patch: no files were changed by this attempt. {reason}")
}

/// The claimed files were not free, or their filesystem did not answer, until the deadline. Nothing is
/// wrong with the patch itself.
pub(super) fn patch_workspace_busy(message: String, kept: bool) -> ToolFailure {
    let mut failure = ToolFailure::no_effects(ToolFailureCode::RetryableFailure, not_patched(&message));
    failure.safe_next_actions = vec![
        if kept { RESUBMIT_KEPT_PATCH } else { RESUBMIT_UNCHANGED_PATCH }.into(),
    ];
    failure
}

pub(super) const PATCH_WORKSPACE_CANCELLED: &str = "apply_patch cancelled while waiting for the workspace";

pub(super) fn patch_workspace_cancelled() -> ToolFailure {
    let mut failure = ToolFailure::no_effects(ToolFailureCode::Cancelled, PATCH_WORKSPACE_CANCELLED);
    failure.safe_next_actions = vec![
        RESPECT_PATCH_CANCELLATION.into(),
    ];
    failure
}

pub(super) enum PatchWorkspaceWaitError {
    Cancelled,
    Admission(AdmissionRefusal),
}

impl From<PatchWorkspaceWaitError> for FunctionCallError {
    fn from(error: PatchWorkspaceWaitError) -> Self {
        match error {
            PatchWorkspaceWaitError::Cancelled => Self::structured(patch_workspace_cancelled()),
            PatchWorkspaceWaitError::Admission(AdmissionRefusal::Busy(message) | AdmissionRefusal::Unanswered(message)) =>
                Self::structured(patch_workspace_busy(message, /*kept*/ false)),
            PatchWorkspaceWaitError::Admission(refusal) => patch_admission_refused(refusal),
        }
    }
}

pub(super) async fn acquire_patch_workspace(
    cwd: &codex_utils_absolute_path::AbsolutePathBuf,
    additions: Option<&[PathBuf]>,
    cancellation_token: &tokio_util::sync::CancellationToken,
    turn_timing_state: &Arc<crate::turn_timing::TurnTimingState>,
    holder: crate::scoped_workspace_gate::WorkspaceGateCall,
    nested_deadline: Option<std::time::Instant>,
) -> Result<crate::scoped_workspace_gate::WorkspaceLease, PatchWorkspaceWaitError> {
    // Waiting for another patch is tool activity, not model orchestration or
    // executor setup. Validation has a separate gate.
    let _tool_wait = turn_timing_state.begin_tool_execution();
    let _phase = crate::tools::tool_dispatch_trace::begin_tool_phase("patch_gate_wait");
    // The admitted lease names this call, so a patch that times out behind it
    // in any session of this process can attribute its wait.
    let claim = additions.map_or(OperationClaim::Workspace, OperationClaim::Endpoints);
    let acquisition = crate::workspace_operation_gate::acquire_patch_operation_with_timeout(
        cwd, claim, holder, nested_deadline,
    );
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(PatchWorkspaceWaitError::Cancelled),
        permit = acquisition => permit.map_err(PatchWorkspaceWaitError::Admission),
    }
}

pub(super) fn native_addition_paths(hunks: &[Hunk]) -> Option<Vec<PathBuf>> {
    if hunks.is_empty() || hunks.len() > 64 {
        return None;
    }
    hunks
        .iter()
        .map(|hunk| match hunk {
            Hunk::AddFile { path, .. } => Some(path.clone()),
            Hunk::UpdateFile {
                path,
                move_path: None,
                ..
            } => Some(path.clone()),
            _ => None,
        })
        .collect()
}
