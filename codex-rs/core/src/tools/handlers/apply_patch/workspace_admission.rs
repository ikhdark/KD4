//! Owns waiting for the workspace lease a patch runs under.

use std::path::PathBuf;
use std::sync::Arc;

use codex_apply_patch::Hunk;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;

const RESOLVE_ADMISSION_BEFORE_PATCHING: &str =
    "Resolve the reported admission issue through the owning checkout and native guarded workflow before submitting a patch.";
const RESPECT_PATCH_CANCELLATION: &str =
    "Respect the cancellation; do not reissue the patch automatically.";

fn patch_admission_refused(message: String, kind: &str) -> FunctionCallError {
    let mut failure = ToolFailure::handler_refusal(ToolFailureCode::Failed, message, kind);
    failure.safe_next_actions = vec![
        RESOLVE_ADMISSION_BEFORE_PATCHING.into(),
    ];
    FunctionCallError::structured(failure)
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
    Admission(String),
}

impl From<PatchWorkspaceWaitError> for FunctionCallError {
    fn from(error: PatchWorkspaceWaitError) -> Self {
        match error {
            PatchWorkspaceWaitError::Cancelled => Self::structured(patch_workspace_cancelled()),
            PatchWorkspaceWaitError::Admission(error) => {
                patch_admission_refused(error, "workspace_admission")
            }
        }
    }
}

pub(super) async fn acquire_patch_workspace(
    cwd: &codex_utils_absolute_path::AbsolutePathBuf,
    additions: Option<&[PathBuf]>,
    cancellation_token: &tokio_util::sync::CancellationToken,
    turn_timing_state: &Arc<crate::turn_timing::TurnTimingState>,
    holder: crate::scoped_workspace_gate::WorkspaceGateCall,
) -> Result<crate::scoped_workspace_gate::WorkspaceLease, PatchWorkspaceWaitError> {
    // Waiting for another patch is tool activity, not model orchestration or
    // executor setup. Validation has a separate gate.
    let _tool_wait = turn_timing_state.begin_tool_execution();
    let _phase = crate::tools::tool_dispatch_trace::begin_tool_phase("patch_gate_wait");
    // The admitted lease names this call, so a patch that times out behind it
    // in any session of this process can attribute its wait.
    let acquisition = crate::scoped_workspace_gate::WORKSPACE_GATE_CALL.scope(
        holder,
        crate::workspace_operation_gate::acquire_patch_additions_with_timeout(cwd, additions),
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
