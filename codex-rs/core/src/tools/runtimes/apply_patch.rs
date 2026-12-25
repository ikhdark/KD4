//! Apply Patch runtime: executes verified patches under the orchestrator.
//!
//! Assumes `apply_patch` verification/approval happened upstream. Reuses the
//! local turn environment filesystem.
//! Approval and source-write scope checks remain independent of full host access.
use crate::session::turn_context::TurnEnvironment;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::ApplyPatchAction;
use codex_exec_server::FileSystemSandboxContext;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::FileChange;
use codex_utils_path_uri::PathUri;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
pub(crate) use crate::tools::runtimes::patch_failure::patch_failure;
pub(crate) use crate::tools::runtimes::patch_failure::patch_failure_kind;

mod assignment;

#[derive(Debug)]
pub struct ApplyPatchRequest {
    pub(crate) native_checkpoint: crate::tools::handlers::apply_patch_operations::NativeCheckpoint,
    pub(crate) workspace_lease: Arc<crate::scoped_workspace_gate::WorkspaceLease>,
    pub turn_environment: TurnEnvironment,
    pub action: ApplyPatchAction,
    pub file_paths: Vec<PathUri>,
    pub changes: std::collections::HashMap<PathBuf, FileChange>,
    pub exec_approval_requirement: ExecApprovalRequirement,
    pub permissions_preapproved: bool,
    pub cancellation_token: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
pub struct ApplyPatchRuntime {
    committed_delta: AppliedPatchDelta,
    patch_mismatch: Option<codex_apply_patch::PatchContextMismatch>,
    revision_guard_mismatch: bool,
    failure: Option<codex_protocol::tool_failure::ToolFailure>,
    reconciliation: Option<(Arc<crate::tools::source_path_repair::completion::Admission>, Vec<String>)>,
    mutation_in_progress: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Preserve the authorized relative name for each exact native endpoint.
    admitted_writes: Option<(codex_agent_task_store::AttemptId, std::collections::HashMap<PathUri, String>)>,
}

#[derive(Debug)]
pub struct ApplyPatchRuntimeOutput {
    pub exec_output: ExecToolCallOutput,
    pub delta: AppliedPatchDelta,
}

impl ApplyPatchRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_reconciliation(
        &mut self,
        admission: Arc<crate::tools::source_path_repair::completion::Admission>,
        diagnostics: &[String],
    ) {
        self.reconciliation = Some((admission, diagnostics.to_vec()));
    }

    pub(crate) fn release_reconciliation(&mut self) {
        self.reconciliation = None;
    }

    pub fn mutation_in_progress(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.mutation_in_progress.clone()
    }

    pub fn committed_delta(&self) -> &AppliedPatchDelta {
        &self.committed_delta
    }

    pub(crate) fn patch_mismatch(&self) -> Option<&codex_apply_patch::PatchContextMismatch> {
        self.patch_mismatch.as_ref()
    }

    pub(crate) fn revision_guard_mismatch(&self) -> bool {
        self.revision_guard_mismatch
    }

    pub(crate) fn failure(&self) -> Option<&codex_protocol::tool_failure::ToolFailure> {
        self.failure.as_ref()
    }

    fn file_system_sandbox_context_for_attempt(
        _req: &ApplyPatchRequest,
        _attempt: &SandboxAttempt<'_>,
    ) -> Option<FileSystemSandboxContext> {
        // Compatibility permission hints do not install a sandbox.
        // Source-write scope checks remain separate.
        None
    }
}

impl ToolRuntime<ApplyPatchRequest, ApplyPatchRuntimeOutput> for ApplyPatchRuntime {
    async fn run(
        &mut self,
        req: &ApplyPatchRequest,
        attempt: &SandboxAttempt<'_>,
        ctx: &ToolCtx,
    ) -> Result<ApplyPatchRuntimeOutput, ToolError> {
        self.mutation_in_progress
            .store(true, std::sync::atomic::Ordering::Release);
        let result = async {
            self.validate_assignment(ctx, req).await?;
            let started_at = Instant::now();
            let fs = req.turn_environment.environment.get_filesystem();
            let sandbox = Self::file_system_sandbox_context_for_attempt(req, attempt);
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result = codex_apply_patch::apply_checked_patch_with_cancellation(
                &req.action,
                &mut stdout,
                &mut stderr,
                fs.as_ref(),
                sandbox.as_ref(),
                &|| req.cancellation_token.is_cancelled(),
                Some(crate::tools::handlers::apply_patch::publication_refusal),
            )
            .await;
            let stdout = String::from_utf8_lossy(&stdout).into_owned();
            let mut stderr = String::from_utf8_lossy(&stderr).into_owned();
            let failed = result.is_err();
            let exit_code = if failed { 1 } else { 0 };
            let (delta, failure_kind) = match result {
                Ok(delta) => (delta, "none"),
                Err(failure) => {
                    let (error, delta) = failure.into_parts();
                    self.failure = Some(patch_failure(&error));
                    self.revision_guard_mismatch = error.is_revision_guard_mismatch();
                    // Preflight reports conflicts in order, so the first typed
                    // mismatch is the one a retry must correct first.
                    self.patch_mismatch = error.context_mismatches().first().cloned();
                    let kind = patch_failure_kind(&error);
                    (delta, kind)
                }
            };
            self.committed_delta.append(delta);
            if (!failed || !self.committed_delta.has_no_effects())
                && let Err(error) = req.native_checkpoint.publish(
                    &format!("{stdout}{stderr}"), !failed, &self.committed_delta,
                    &req.turn_environment.environment_id, self.failure.clone(),
                ).await
            {
                tracing::warn!(%error, "could not retain declared operation's native settlement");
            }
            if let Some((admission, diagnostics)) = self.reconciliation.as_ref()
                && let Err(error) = admission.checkpoint_native(
                    &self.committed_delta, !failed, diagnostics,
                ).await
            {
                // Retain the exact result: outer finalization retries custody.
                // A failure to persist must not turn this into a patch replay.
                tracing::warn!(%error, "could not checkpoint managed patch at native settlement");
            }
            let retry_safe = self.committed_delta.has_no_effects();
            // A patch that provably wrote nothing adds nothing to the ledger.
            if let Some((attempt_id, paths)) = self.admitted_writes.take()
                && !retry_safe
            {
                let coordinator = ctx.session.services.agent_control.task_coordinator();
                let written = self.committed_delta.changes().iter()
                    .flat_map(|change| std::iter::once(change.path_uri()).chain(change.move_path_uri()))
                    .map(|path| paths.get(path).cloned())
                    .collect::<Option<Vec<_>>>();
                if self.committed_delta.is_exact() && !self.committed_delta.has_cleanup()
                    && let Some(written) = written
                {
                    coordinator.record_attempt_writes(attempt_id, written);
                } else {
                    coordinator.forget_attempt_writes(attempt_id);
                }
            }
            if failed && !retry_safe {
                stderr.push_str("Automatic patch retry withheld because files changed or a failed write may have changed them.\n");
            }
            let output = ExecToolCallOutput {
                exit_code,
                stdout: StreamOutput::new(stdout.clone()),
                stderr: StreamOutput::new(stderr.clone()),
                aggregated_output: StreamOutput::new(format!("{stdout}{stderr}")),
                duration: started_at.elapsed(),
                timed_out: false,
            };
            ctx.session.services.session_telemetry.counter(
                "codex.apply_patch.attempt", 1,
                &[
                    ("outcome", if failed { "failed" } else { "success" }),
                    ("failure_kind", failure_kind),
                    ("mutation", if retry_safe {
                        "none"
                    } else if self.committed_delta.is_exact() {
                        "exact"
                    } else {
                        "uncertain"
                    }),
                ],
            );

            Ok(ApplyPatchRuntimeOutput {
                exec_output: output,
                delta: self.committed_delta.clone(),
            })
        }
        .await;
        self.mutation_in_progress
            .store(false, std::sync::atomic::Ordering::Release);
        result
    }
}
