//! Owns the start and end item of a patch with its recorded effects.

use std::collections::HashMap;
use std::path::PathBuf;

use codex_apply_patch::AppliedPatchDelta;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::items::FileChangeEffect;
use codex_protocol::items::FileChangeEffects;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyStatus;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::ToolEventCtx;
use super::execution_error;
use super::turn_diff::update_turn_diff;
use crate::FunctionCallError;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::handlers::workspace::Bridge;
use crate::tools::orchestrator::REJECTED_BY_USER;
use crate::tools::sandboxing::ToolError;

const PATCH_REJECTED_BY_USER: &str = "patch rejected by user";

pub(crate) struct PatchEvents {
    pub changes: HashMap<PathBuf, FileChange>,
    pub auto_approved: bool,
    pub environment: TurnEnvironment,
}

impl PatchEvents {
    fn item(&self, call_id: &str) -> FileChangeItem {
        FileChangeItem {
            effects: None,
            environment: Some(self.environment.provenance()),
            id: call_id.to_string(),
            changes: self.changes.clone(),
            status: None,
            auto_approved: None,
            stdout: None,
            stderr: None,
        }
    }

    pub async fn begin(&self, ctx: ToolEventCtx<'_>) {
        let item = TurnItem::FileChange(FileChangeItem {
            auto_approved: Some(self.auto_approved),
            ..self.item(ctx.call_id)
        });
        ctx.session.emit_turn_item_started(ctx.turn, &item).await;
    }

    pub async fn finish(
        &self,
        ctx: ToolEventCtx<'_>,
        out: Result<ExecToolCallOutput, ToolError>,
        delta: &AppliedPatchDelta,
        workspace_bridges: &[Bridge],
    ) -> Result<String, FunctionCallError> {
        let (status, stdout, stderr, result) = match out {
            Ok(output) => {
                // Preserve the producer's complete edit summary. The registry
                // retains the canonical patch result before projecting it.
                let content = output.aggregated_output.text;
                let (status, result) = if output.exit_code == 0 {
                    (PatchApplyStatus::Completed, Ok(content))
                } else {
                    (PatchApplyStatus::Failed, Err(FunctionCallError::RespondToModel(content)))
                };
                (status, output.stdout.text, output.stderr.text, result)
            }
            Err(ToolError::Codex(error)) => failed(execution_error(&error)),
            Err(ToolError::Rejected(message)) => failed(message),
            Err(ToolError::ApprovalRefused(failure)) => refused(failure),
            // Execution-path denials have unknown effects, unlike a refusal
            // certified by the approval owner before the attempt.
            Err(ToolError::Denied(message)) => refused(Box::new(ToolFailure::new(
                ToolFailureCode::PermissionDenied,
                message,
            ))),
        };
        self.publish_end(ctx, status, stdout, stderr, delta).await;
        update_turn_diff(ctx, delta, workspace_bridges).await;
        result
    }

    async fn publish_end(
        &self,
        ctx: ToolEventCtx<'_>,
        status: PatchApplyStatus,
        stdout: String,
        stderr: String,
        delta: &AppliedPatchDelta,
    ) {
        let effects = patch_effects(delta);
        let changed_paths = effects.changes.iter().filter(|change| change.before != change.after)
            .map(|change| change.path.to_path_buf()).collect::<std::collections::BTreeSet<_>>();
        if !effects.exact || !changed_paths.is_empty() {
            crate::tools::source_changes::published(ctx.turn, &changed_paths);
            ctx.session.invalidate_tool_history_sources(
                effects.exact.then_some(changed_paths), Some(ctx.call_id),
            ).await;
        }
        let item = TurnItem::FileChange(FileChangeItem {
            effects: Some(effects),
            status: Some(status),
            stdout: Some(stdout),
            stderr: Some(stderr),
            ..self.item(ctx.call_id)
        });
        ctx.session.emit_turn_item_completed(ctx.turn, item).await;
    }
}

type PatchEnd = (PatchApplyStatus, String, String, Result<String, FunctionCallError>);

fn failed(message: String) -> PatchEnd {
    (
        PatchApplyStatus::Failed,
        String::new(),
        message.clone(),
        Err(FunctionCallError::RespondToModel(message)),
    )
}

fn refused(mut failure: Box<ToolFailure>) -> PatchEnd {
    if failure.message == REJECTED_BY_USER {
        failure.message = PATCH_REJECTED_BY_USER.to_string();
    }
    let before_execution = failure.execution_state == ToolExecutionState::NotStarted
        && failure.effects == ToolEffectsState::None;
    let status = if failure.code == ToolFailureCode::PermissionDenied && before_execution {
        PatchApplyStatus::Declined
    } else {
        PatchApplyStatus::Failed
    };
    (status, String::new(), failure.message.clone(), Err(FunctionCallError::Structured(failure)))
}

fn patch_effects(delta: &AppliedPatchDelta) -> FileChangeEffects {
    if delta.has_no_effects() {
        return FileChangeEffects { changes: Vec::new(), exact: true };
    }
    let mut changes = Vec::new();
    for change in delta.changes() {
        // Report writes in publication order, not lineage order.
        for endpoint in change.endpoints().source_first().rev() {
            let Some(uri) = endpoint.uri else { continue };
            changes.push(FileChangeEffect {
                path: uri.clone(),
                before: endpoint.before.map(str::to_owned),
                after: endpoint.after.map(str::to_owned),
            });
        }
    }
    // FileChangeEffects contains only target paths, not retained cleanup files.
    FileChangeEffects { changes, exact: delta.is_exact() && !delta.has_cleanup() }
}
