//! Owns an admitted patch until its effects are settled.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use codex_apply_patch::AppliedPatchChange;
use codex_apply_patch::AppliedPatchFileChange;
use crate::FunctionCallError;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::events::PatchEvents;
use crate::tools::events::ToolEventCtx;
use super::conflict::merged_edits;
use super::conflict::other_writers_note;
use super::policy::file_paths_for_action;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntimeOutput;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;

use crate::tools::handlers::workspace;
use crate::tools::handlers::apply_patch::literal_review::javascript_literal_note;
use crate::tools::handlers::code_graph::stale_use_diagnostics;

const PATCH_CANCELLATION_IS_NOT_ROLLBACK: &str =
    "Patch operation was cancelled; cancellation is not rollback.";
const PATCH_FAILED_INSPECT_RECEIPT: &str =
    "Patch failed; inspect the retained diagnostic and committed receipt.";

/// The file a change leaves behind and, for a move, the one it came from.
fn edited_paths(change: &AppliedPatchChange) -> impl Iterator<Item = &Path> {
    let destination = match &change.change {
        AppliedPatchFileChange::Update { move_path, .. } => move_path.as_deref(),
        AppliedPatchFileChange::Add { .. } | AppliedPatchFileChange::Delete { .. } => None,
    };
    destination.into_iter().chain(std::iter::once(change.path.as_path()))
}

// Keep the Send contract at the concrete approval/runtime boundary, before
// the returned future is captured by the terminal task's cancellation poller.
fn orchestrate_patch<'a>(
    runtime: &'a mut ApplyPatchRuntime,
    req: &'a ApplyPatchRequest,
    tool_ctx: &'a ToolCtx,
) -> impl Future<Output = Result<ApplyPatchRuntimeOutput, ToolError>> + Send + 'a {
    ToolOrchestrator::run(
        runtime,
        req,
        tool_ctx,
        tool_ctx.turn.as_ref(),
    )
}

// An admitted patch owns its filesystem operations, mutation evidence and diff
// publication until they settle, even if the dispatch waiter is force-aborted.
pub(in crate::tools::handlers) async fn run_owned_patch(
    req: ApplyPatchRequest,
    tool_ctx: ToolCtx,
    tracker: Option<SharedTurnDiffTracker>,
    events: PatchEvents,
    mut reconciliation: crate::tools::source_path_repair::Reconciliation,
    preview: Option<super::PatchPreview>,
) -> Result<ApplyPatchToolOutput, FunctionCallError> {
    let terminal_tasks = tool_ctx.session.terminal_tasks.clone();
    let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
    let operation = async move {
        let started = std::time::Instant::now();
        let event_ctx = ToolEventCtx {
            session: tool_ctx.session.as_ref(),
            turn: tool_ctx.turn.as_ref(),
            call_id: &tool_ctx.call_id,
            turn_diff_tracker: tracker.as_ref(),
        };
        // Register reconciliation evidence before native mutation, including
        // additions-only. A patch whose evidence cannot be registered is applied
        // under the same permissions; tracking never decides whether a patch may run.
        let admission = reconciliation.register(&req.action, &tool_ctx).await;
        events.begin(event_ctx).await;
        if let Some(preview) = preview {
            preview.started();
        }
        // Audit the whole prepared operation while its workspace lease is held.
        // A refused or cancelled proposal must not advance the committed edit clock.
        let reedit = if let Some(tracker) = &tracker {
            tracker.lock().await.review_reedit(&req.action)
        } else {
            None
        };
        let mut runtime = ApplyPatchRuntime::new();
        let admission = admission.map(Arc::new);
        if let Some(admission) = &admission {
            runtime.set_reconciliation(Arc::clone(admission), reconciliation.native_diagnostics());
        }
        let mutation_in_progress = runtime.mutation_in_progress();
        let out = {
            let execution = orchestrate_patch(&mut runtime, &req, &tool_ctx);
            tokio::pin!(execution);
            let cancelled = req.cancellation_token.cancelled();
            tokio::pin!(cancelled);
            // Approval/hook waits remain cancellable. Once run() enters
            // mutation evidence or filesystem work, drive it through finalization.
            // Check again after polling: an attempt can finish and enter a retry
            // approval in the same poll, which must not strand a cancelled task.
            let mut cancellation_seen = false;
            std::future::poll_fn(|cx| {
                cancellation_seen = cancellation_seen
                    || std::future::Future::poll(cancelled.as_mut(), cx).is_ready();
                let can_cancel = || {
                    cancellation_seen && !mutation_in_progress.load(std::sync::atomic::Ordering::Acquire)
                };
                if !can_cancel() {
                    let result = std::future::Future::poll(execution.as_mut(), cx);
                    if result.is_ready() || !can_cancel() {
                        return result;
                    }
                }
                std::task::Poll::Ready(Err(ToolError::Denied(
                    "apply_patch cancelled before mutation".to_string(),
                )))
            })
            .await
        };
        let (mut out, delta) = match out {
            Ok(output) => (Ok(output.exec_output), output.delta),
            Err(_)
                if req.cancellation_token.is_cancelled()
                    && !runtime.committed_delta().has_no_effects() =>
            {
                // Declined means no mutation to the event consumer. A cancelled
                // retry can follow real writes, so publish a failed output and
                // retain the delta for invalidation and the visible turn diff.
                let message = format!(
                    "apply_patch cancelled after mutation\n{}",
                    runtime.committed_delta().failure_summary(),
                );
                let output = codex_protocol::exec_output::ExecToolCallOutput {
                    exit_code: 1,
                    stdout: codex_protocol::exec_output::StreamOutput::new(String::new()),
                    stderr: codex_protocol::exec_output::StreamOutput::new(message.clone()),
                    aggregated_output: codex_protocol::exec_output::StreamOutput::new(message),
                    duration: started.elapsed(),
                    timed_out: false,
                };
                (Ok(output), runtime.committed_delta().clone())
            }
            Err(error) => (Err(error), runtime.committed_delta().clone()),
        };
        let mut workspace_bridges = Vec::new();
        use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
        let terminal_failure = if req.cancellation_token.is_cancelled() {
            Some(ToolFailure::new(ToolFailureCode::Cancelled, PATCH_CANCELLATION_IS_NOT_ROLLBACK))
        } else if let Err(crate::tools::sandboxing::ToolError::ApprovalRefused(failure)) = &out {
            Some(failure.as_ref().clone())
        } else if matches!(&out, Err(crate::tools::sandboxing::ToolError::Denied(_))) {
            Some(ToolFailure::new(ToolFailureCode::PermissionDenied, "Patch execution was denied by the active permission policy."))
        } else { runtime.failure().cloned() };
        runtime.release_reconciliation();
        let admission = admission.map(|admission| Arc::try_unwrap(admission)
            .unwrap_or_else(|_| unreachable!("native patch attempt retained a completed admission")));
        let mut reconciliation_note = reconciliation.finish(
            &tool_ctx,
            admission,
            out.as_ref().is_ok_and(|output| output.exit_code == 0),
            runtime.committed_delta(),
        ).await;
        if let Ok(output) = &mut out
            && let Some(note) = reconciliation_note.take()
        {
            output.stdout.text.push('\n');
            output.stdout.text.push_str(&note);
            output.aggregated_output.text.push('\n');
            output.aggregated_output.text.push_str(&note);
        }
        tool_ctx.session.services.agents_md_manager.note_edits(
            &tool_ctx.turn.config,
            &req.turn_environment,
            runtime.committed_delta().changes().iter().flat_map(edited_paths),
        );
        let home = tool_ctx.turn.config.codex_home.as_path();
        let owner = tool_ctx.session.thread_id.to_string();
        let parent = tool_ctx.turn.session_source.parent_thread_id().map(|id| id.to_string())
            .or_else(|| {
                std::env::var("CODEX_THREAD_ID").ok()
                    .and_then(|value| codex_protocol::ThreadId::from_string(&value).ok())
                    .map(|id| id.to_string())
                    .filter(|id| id != &owner)
            });
        crate::tools::read_revisions::remember_written(runtime.committed_delta());
        // Before this patch is recorded, which would make it the newest edit of its files.
        let merged_edits = merged_edits(home, &owner, runtime.committed_delta()).await;
        match workspace::record(home, &owner, parent, &tool_ctx.turn.sub_id, runtime.committed_delta()).await {
            Ok(bridges) => workspace_bridges = bridges,
            Err(error) => tracing::warn!(target: super::APPLY_PATCH_TRACE_TARGET, %error, "workspace journal unavailable; no ownership inferred"),
        }
        // Disjoint patches can finish concurrently on the same turn tracker.
        let mut result = events.finish(event_ctx, out, &delta, &workspace_bridges).await;
        if let Err(FunctionCallError::RespondToModel(text)) = &mut result
            && let Some(note) = reconciliation_note
        {
            text.push('\n');
            text.push_str(&note);
        }
        let parsed = (runtime.committed_delta().manifest().is_empty()
            || matches!(&result, Err(FunctionCallError::RespondToModel(_))))
            .then(|| codex_apply_patch::parse_patch(&req.action.patch).ok())
            .flatten();
        let unattempted;
        let receipt_delta = if runtime.committed_delta().manifest().is_empty() {
            unattempted = parsed.as_ref().map(|args|
                codex_apply_patch::AppliedPatchDelta::unattempted(&args.hunks, &req.action.cwd))
                .unwrap_or_default();
            &unattempted
        } else { runtime.committed_delta() };
        let mut output = match result {
            Ok(text) => {
                let mut output = ApplyPatchToolOutput::from_delta(
                    text,
                    true,
                    receipt_delta,
                    tool_ctx.call_id.clone(),
                );
                if !req.cancellation_token.is_cancelled()
                    && let Some(note) = javascript_literal_note(&req.action, receipt_delta)
                {
                    output.diagnostics.push(note);
                }
                tool_ctx.session.services.retained_patches.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .overtake(receipt_delta);
                output.diagnostics.extend(reedit);
                output.diagnostics.extend(merged_edits);
                // Every effect is settled, so other patches need not wait for a hint.
                drop(req.workspace_lease);
                let stale = tokio::select! {
                    biased;
                    () = req.cancellation_token.cancelled() => Vec::new(),
                    stale = stale_use_diagnostics(receipt_delta) => stale,
                };
                output.diagnostics.extend(stale);
                output.manifest_edits = super::architecture_note::manifest_edits(receipt_delta);
                Ok(output)
            }
            Err(FunctionCallError::RespondToModel(text)) => {
                let replayable = parsed.as_ref().is_some_and(|args| {
                    super::retries::can_offer_retry(&args.hunks, runtime.revision_guard_mismatch())
                });
                let retry = (replayable
                    && !terminal_failure.as_ref().is_some_and(|failure|
                        matches!(failure.code, ToolFailureCode::PermissionDenied | ToolFailureCode::Cancelled)))
                    .then(|| {
                        tool_ctx
                            .session
                            .services
                            .retained_patches
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(
                                &req.action.patch,
                                &req.action.cwd,
                                runtime.committed_delta(),
                                None,
                            )
                    })
                    .flatten();
                let failure = terminal_failure.unwrap_or_else(||
                    codex_protocol::tool_failure::ToolFailure::new(
                        codex_protocol::tool_failure::ToolFailureCode::Failed,
                        PATCH_FAILED_INSPECT_RECEIPT,
                    ));
                let mut text = text;
                text.push_str(&other_writers_note(home, &owner, file_paths_for_action(&req.action)).await);
                Ok(ApplyPatchToolOutput::from_delta(
                    text,
                    false,
                    receipt_delta,
                    tool_ctx.call_id.clone(),
                )
                .with_retry(retry)
                .with_patch_mismatch(runtime.patch_mismatch())
                .with_failure(failure))
            }
            Err(error) => Err(error),
        }?;
        if let Some(notice) = reconciliation.coverage_notice() {
            output.diagnostics.insert(0, notice);
        }
        Ok(output)
    };
    terminal_tasks
        .spawn(async move {
            match timing {
                Some(timing) => {
                    crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing(timing, operation)
                        .await
                }
                None => operation.await,
            }
        })
        .await
        .map_err(|error| {
            FunctionCallError::Fatal(format!("apply_patch completion task failed: {error}"))
        })?
}
