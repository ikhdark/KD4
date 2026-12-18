//! Apply Patch runtime: executes verified patches under the orchestrator.
//!
//! Assumes `apply_patch` verification/approval happened upstream. Reuses the
//! local turn environment filesystem.
//! Approval and source-write scope checks remain independent of full host access.
use crate::session::turn_context::TurnEnvironment;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::Approvable;
use crate::tools::sandboxing::ApprovalCtx;
use crate::tools::sandboxing::ApprovalResolution;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::PermissionRequestPayload;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use crate::tools::sandboxing::with_cached_approval;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::ApplyPatchAction;
use codex_exec_server::FileSystemSandboxContext;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::FileChange;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

mod assignment;

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize)]
pub(crate) struct ApplyPatchApprovalKey {
    environment_id: String,
    approval_scope_id: String,
    path: PathUri,
}

/// Keeps approval for a less-restricted retry separate from ordinary patch
/// approval. `ApprovalStore` includes the key type in its serialized namespace.
#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize)]
struct ApplyPatchEscalationApprovalKey(ApplyPatchApprovalKey);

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
    /// Typed-attempt endpoints this patch was admitted for; recorded in the
    /// attempt's write ledger once the patch changed files.
    admitted_writes: Option<(codex_agent_task_store::AttemptId, Vec<String>)>,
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

impl Approvable<ApplyPatchRequest> for ApplyPatchRuntime {
    type ApprovalKey = ApplyPatchApprovalKey;

    fn approval_keys(&self, req: &ApplyPatchRequest) -> Vec<Self::ApprovalKey> {
        req.file_paths
            .iter()
            .cloned()
            .map(|path| ApplyPatchApprovalKey {
                environment_id: req.turn_environment.environment_id.clone(),
                approval_scope_id: req
                    .turn_environment
                    .environment
                    .approval_scope_id()
                    .to_string(),
                path,
            })
            .collect()
    }

    fn start_approval_async<'a>(
        &'a mut self,
        req: &'a ApplyPatchRequest,
        ctx: ApprovalCtx<'a>,
    ) -> BoxFuture<'a, ApprovalResolution> {
        let session = ctx.session;
        let turn = ctx.turn;
        let call_id = ctx.call_id.to_string();
        let retry_reason = ctx.retry_reason.clone();
        let approval_keys = self.approval_keys(req);
        let changes = req.changes.clone();
        Box::pin(async move {
            if req.permissions_preapproved && retry_reason.is_none() {
                return ApprovalResolution::preapproved();
            }
            if let Some(reason) = retry_reason {
                let escalation_approval_keys = approval_keys
                    .into_iter()
                    .map(ApplyPatchEscalationApprovalKey)
                    .collect();
                return with_cached_approval(
                    &session.services,
                    "apply_patch",
                    escalation_approval_keys,
                    || async move {
                        session
                            .request_patch_approval(
                                turn,
                                call_id,
                                changes,
                                Some(reason),
                                /*grant_root*/ None,
                            )
                            .await
                    },
                )
                .await;
            }

            with_cached_approval(
                &session.services,
                "apply_patch",
                approval_keys,
                || async move {
                    session
                        .request_patch_approval(
                            turn, call_id, changes, /*reason*/ None, /*grant_root*/ None,
                        )
                        .await
                },
            )
            .await
        })
    }

    // apply_patch approvals are decided upstream by assess_patch_safety.
    //
    // This override ensures the orchestrator runs the patch approval flow when required instead
    // of falling back to the global exec approval policy.
    fn exec_approval_requirement(
        &self,
        req: &ApplyPatchRequest,
    ) -> Option<ExecApprovalRequirement> {
        Some(req.exec_approval_requirement.clone())
    }

    fn permission_request_payload(
        &self,
        req: &ApplyPatchRequest,
    ) -> Option<PermissionRequestPayload> {
        Some(PermissionRequestPayload {
            tool_name: HookToolName::apply_patch(),
            tool_input: serde_json::json!({ "command": req.action.patch }),
        })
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
            let result = codex_apply_patch::apply_verified_patch_with_cancellation(
                &req.action,
                &mut stdout,
                &mut stderr,
                fs.as_ref(),
                sandbox.as_ref(),
                &|| req.cancellation_token.is_cancelled(),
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
                    match error.primary_error() {
                        codex_apply_patch::ApplyPatchError::PatchContextMismatch(mismatch) => {
                            self.patch_mismatch = Some(mismatch.clone());
                        }
                        codex_apply_patch::ApplyPatchError::MultiplePatchConflicts {
                            mismatches,
                            ..
                        } => {
                            self.patch_mismatch = mismatches.first().cloned();
                        }
                        _ => {}
                    }
                    let kind = patch_failure_kind(&error);
                    (delta, kind)
                }
            };
            self.committed_delta.append(delta);
            if (!failed || !self.committed_delta.is_empty() || !self.committed_delta.is_exact())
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
            let retry_safe = self.committed_delta.is_empty() && self.committed_delta.is_exact();
            // A patch that provably wrote nothing adds nothing to the ledger.
            if let Some((attempt_id, paths)) = self.admitted_writes.take()
                && !retry_safe
            {
                ctx.session.services.agent_control.task_coordinator()
                    .record_attempt_writes(attempt_id, paths);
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
                    ("mutation", if self.committed_delta.is_empty() && self.committed_delta.is_exact() {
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

pub(crate) fn patch_failure_kind(error: &codex_apply_patch::ApplyPatchError) -> &'static str {
    use codex_apply_patch::ApplyPatchError;
    match error {
        ApplyPatchError::PatchContextMismatch(mismatch) => match mismatch.kind {
            codex_apply_patch::PatchContextMismatchKind::AmbiguousMatch => "ambiguous_match",
            _ => "context_mismatch",
        },
        ApplyPatchError::ParseError(_) => "parse",
        ApplyPatchError::IoError(_) => "io",
        ApplyPatchError::ComputeReplacements(_) => "replacement",
        ApplyPatchError::RevisionGuardMismatch(_) => "revision_guard_mismatch",
        ApplyPatchError::MultiplePatchConflicts { .. } => "multiple_conflicts",
        ApplyPatchError::PathUri(_) => "path",
        ApplyPatchError::PreflightRejected { error, .. } => patch_failure_kind(error),
    }
}

/// Classify only typed owner evidence, never diagnostic substrings or patch bodies.
pub(crate) fn patch_failure(error: &codex_apply_patch::ApplyPatchError) -> codex_protocol::tool_failure::ToolFailure {
    use codex_apply_patch::{ApplyPatchError, PatchContextMismatchKind};
    use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode, ToolFieldError};
    let error = error.primary_error();
    let mismatch_code = |kind| match kind {
        PatchContextMismatchKind::StaleRange => ToolFailureCode::StaleInput,
        PatchContextMismatchKind::AmbiguousMatch => ToolFailureCode::AmbiguousAnchor,
        PatchContextMismatchKind::ContextNotFound | PatchContextMismatchKind::ExpectedLinesNotFound => ToolFailureCode::MissingAnchor,
        PatchContextMismatchKind::MalformedRange => ToolFailureCode::InvalidSyntax,
        _ => ToolFailureCode::InvalidInput,
    };
    let code = match error {
        ApplyPatchError::ParseError(_) => ToolFailureCode::InvalidSyntax,
        _ if error.is_revision_guard_mismatch() => ToolFailureCode::StaleInput,
        ApplyPatchError::PatchContextMismatch(mismatch) => mismatch_code(mismatch.kind),
        ApplyPatchError::MultiplePatchConflicts { mismatches, .. } => mismatches.first()
            .map(|mismatch| mismatch_code(mismatch.kind)).unwrap_or(ToolFailureCode::InvalidInput),
        ApplyPatchError::IoError(error) => {
            if std::error::Error::source(error).and_then(|error| error.downcast_ref::<std::io::Error>())
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) {
                ToolFailureCode::PermissionDenied
            } else { ToolFailureCode::Failed }
        }
        _ => ToolFailureCode::InvalidInput,
    };
    let (message, expected) = match code {
        ToolFailureCode::InvalidSyntax => ("Patch syntax is invalid.", "the advertised patch grammar and valid range syntax"),
        ToolFailureCode::StaleInput => ("Patch source revision is stale.", "the current source revision after reconciling intended changes"),
        ToolFailureCode::MissingAnchor => ("Patch anchor or contiguous old lines were not found.", "an existing anchor followed immediately by the complete old lines"),
        ToolFailureCode::AmbiguousAnchor => ("Patch anchor matches more than one location.", "one uniquely identified source location"),
        ToolFailureCode::PermissionDenied => ("Patch filesystem access was denied.", "access permitted by the selected filesystem and host"),
        ToolFailureCode::Failed => ("Patch filesystem operation failed.", "an available target through the selected filesystem owner"),
        _ => ("Patch input does not match the source contract.", "valid paths and ordered, exact source preimages"),
    };
    let mut failure = if matches!(error, ApplyPatchError::IoError(_)) {
        ToolFailure::new(code, message).with_completed_execution()
    } else {
        ToolFailure::no_effects(code, message)
    };
    failure.field_errors.push(ToolFieldError {
        path: String::new(), expected: expected.into(), correction: failure.safe_next_actions[0].clone(),
    });
    let mismatches = match error {
        ApplyPatchError::PatchContextMismatch(mismatch) => std::slice::from_ref(mismatch),
        ApplyPatchError::MultiplePatchConflicts { mismatches, .. } => mismatches.as_slice(),
        _ => &[],
    };
    if !mismatches.is_empty() {
        // Preserve full typed evidence in the owner and manifest. Only
        // project what fits in a bounded model-facing diagnostic.
        const CONFLICT_BUDGET: usize = 24 * 1024;
        let mut bytes = 0usize;
        let mut projected = Vec::new();
        for mismatch in mismatches {
            let value = serde_json::json!({
            "code": mismatch_code(mismatch.kind), "kind": mismatch.kind,
            "path": mismatch.canonical_path, "hunk": mismatch.hunk_ordinal, "chunk": mismatch.chunk_ordinal,
            "current_content_sha256": mismatch.current_content_sha256,
            "expected_excerpt": mismatch.expected_excerpt,
            "expected_source_sha256": mismatch.expected_source_sha256,
            "current_line_start": mismatch.current_line_start, "current_line_end": mismatch.current_line_end,
            "current_excerpt": mismatch.current_excerpt,
            "candidate_locations": mismatch.candidate_locations,
            "edits_result_of_hunk": mismatch.edits_result_of_hunk,
            });
            let Ok(encoded) = serde_json::to_vec(&value) else { break };
            bytes = bytes.saturating_add(encoded.len() + 1);
            if bytes > CONFLICT_BUDGET {
                break;
            }
            projected.push(value);
        }
        failure.details = Some(serde_json::json!({
            "conflicts_omitted": mismatches.len() - projected.len(),
            "conflicts": projected,
        }));
    }
    if let ApplyPatchError::ParseError(codex_apply_patch::ParseError::InvalidHunkError { line_number, .. }) = error {
        failure.details = Some(serde_json::json!({"line": line_number}));
    }
    if let ApplyPatchError::ParseError(parse_error) = error {
        // The typed parser error names the failed rule and line. Keep the stable
        // message and `line` detail; add the owner's bounded text beside them.
        failure.details.get_or_insert_with(|| serde_json::json!({}))["owner_diagnostic"] =
            serde_json::Value::String(codex_utils_string::truncate_middle_chars(&parse_error.to_string(), 1_024));
    }
    if let ApplyPatchError::RevisionGuardMismatch(diagnostic) = error {
        // The owner already bounds each available source excerpt; preserve its
        // expected/current identities in the native receipt.
        failure.details = Some(serde_json::json!({"revision_guard_diagnostic": diagnostic}));
    }
    if let ApplyPatchError::MultiplePatchConflicts {
        report,
        revision_guard_mismatch: true,
        ..
    } = error {
        // Preflight already bounds the entire report. A second middle cut
        // can split a site row or lose which original hunk and hash own it.
        failure.details.get_or_insert_with(|| serde_json::json!({}))["revision_guard_diagnostic"] =
            serde_json::Value::String(report.clone());
    }
    if let ApplyPatchError::ComputeReplacements(diagnostic) = error {
        failure.details = Some(serde_json::json!({"owner_diagnostic": diagnostic}));
    }
    failure
}
