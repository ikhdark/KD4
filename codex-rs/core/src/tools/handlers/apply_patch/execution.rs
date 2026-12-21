use std::future::Future;
use std::sync::Arc;
use crate::FunctionCallError;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use super::policy::file_paths_for_action;
use crate::tools::orchestrator::OrchestratorRunResult;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntimeOutput;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use codex_apply_patch::ApplyPatchAction;

use crate::tools::handlers::workspace;

// Keep the Send contract at the concrete approval/runtime boundary, before
// the returned future is captured by the terminal task's cancellation poller.
fn orchestrate_patch<'a>(
    orchestrator: &'a mut ToolOrchestrator,
    runtime: &'a mut ApplyPatchRuntime,
    req: &'a ApplyPatchRequest,
    tool_ctx: &'a ToolCtx,
) -> impl Future<Output = Result<OrchestratorRunResult<ApplyPatchRuntimeOutput>, ToolError>> + Send + 'a {
    orchestrator.run(
        runtime,
        req,
        tool_ctx,
        tool_ctx.turn.as_ref(),
        tool_ctx.turn.approval_policy.value(),
    )
}

// Counted edits can target a few bytes inside multi-megabyte bundles. Inspect
// the verified literals, not a truncated display diff or a later filesystem read.
fn javascript_literal_note(
    action: &ApplyPatchAction,
    delta: &codex_apply_patch::AppliedPatchDelta,
) -> Option<serde_json::Value> {
    let [change] = delta.changes() else {
        return None;
    };
    let extension = change.path.extension()?.to_str()?;
    if !delta.is_exact()
        || change.write_receipt.is_none()
        || !["js", "mjs", "cjs"]
            .iter()
            .any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return None;
    }
    let chunks = action.single_site_literals(change.path_uri())?;
    let (chunk, offset) = review_literals(chunks)?;
    Some(serde_json::json!({
        "kind": "javascript_fragment_syntax", "advisory": true,
        "path": change.path, "chunk": chunk, "replacement_byte": offset,
        "message": format!("Check a possible extra closing delimiter in codex-replace chunk {chunk} at UTF-8 byte {offset} (zero-based). Only the isolated replacement was parsed as a JavaScript expression, not the file."),
    }))
}

fn review_literals<'a>(
    chunks: impl Iterator<Item = (usize, &'a str, &'a str)>,
) -> Option<(usize, usize)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(8);
    let mut budget = 65536usize;
    for (index, removed, added) in chunks.take(64) {
        if std::time::Instant::now() >= deadline {
            break;
        }
        budget = budget.checked_sub(removed.len() + added.len())?;
        if removed.len().max(added.len()) > 8192 {
            continue;
        }
        let old: String = serde_json::from_str(removed).ok()?;
        let new: String = serde_json::from_str(added).ok()?;
        if let Some(pos) = codex_tool_artifacts::source::code_sections::javascript_extra_closer(
            &old, &new, deadline,
        ) {
            return Some((index, pos));
        }
    }
    None
}

// An admitted patch owns its filesystem operations, mutation evidence and diff
// publication until they settle, even if the dispatch waiter is force-aborted.
pub(in crate::tools::handlers) async fn run_owned_patch(
    req: ApplyPatchRequest,
    tool_ctx: ToolCtx,
    tracker: Option<SharedTurnDiffTracker>,
    emitter: ToolEmitter,
    mut reconciliation: crate::tools::source_path_repair::Reconciliation,
) -> Result<ApplyPatchToolOutput, FunctionCallError> {
    let terminal_tasks = tool_ctx.session.terminal_tasks.clone();
    let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
    let operation = async move {
        let started = std::time::Instant::now();
        let event_ctx = ToolEventCtx::new(
            tool_ctx.session.as_ref(),
            tool_ctx.turn.as_ref(),
            &tool_ctx.call_id,
            tracker.as_ref(),
        );
        // Register reconciliation evidence before native mutation, including
        // additions-only. A patch whose evidence cannot be registered is applied
        // untracked; tracking never decides whether a patch may run.
        let admission = match reconciliation.register(&req.action, &tool_ctx).await {
            Ok(admission) => admission,
            Err(error) => {
                tracing::debug!(target: super::APPLY_PATCH_TRACE_TARGET, %error, "managed-patch evidence not registered; applying untracked");
                None
            }
        };
        if let Err(error) = emitter.begin(event_ctx).await {
            if let Some(admission) = admission
                && let Err(evidence_error) = admission.finish(
                    tool_ctx.session.as_ref(), &codex_apply_patch::AppliedPatchDelta::default(),
                    false, &[],
                ).await
            {
                tracing::warn!(target: super::APPLY_PATCH_TRACE_TARGET, %evidence_error, "no-effect managed-patch evidence could not be settled");
            }
            return Err(FunctionCallError::Fatal(error.to_string()));
        }
        // Audit the whole prepared operation while its workspace lease is held.
        // A refused or cancelled proposal must not advance the committed edit clock.
        let reedit = if let Some(tracker) = &tracker {
            tracker.lock().await.review_reedit(&req.turn_environment.environment_id, &req.action)
        } else {
            None
        };
        let mut orchestrator = ToolOrchestrator::new();
        let mut runtime = ApplyPatchRuntime::new();
        let admission = admission.map(Arc::new);
        if let Some(admission) = &admission {
            runtime.set_reconciliation(Arc::clone(admission), reconciliation.native_diagnostics());
        }
        let mutation_in_progress = runtime.mutation_in_progress();
        let out = {
            let execution = orchestrate_patch(&mut orchestrator, &mut runtime, &req, &tool_ctx);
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
                let cancelled = cancellation_seen;
                if cancelled && !mutation_in_progress.load(std::sync::atomic::Ordering::Acquire) {
                    return std::task::Poll::Ready(Err(
                        crate::tools::sandboxing::ToolError::Denied(
                            "apply_patch cancelled before mutation".to_string(),
                        ),
                    ));
                }
                let result = std::future::Future::poll(execution.as_mut(), cx);
                if result.is_pending()
                    && cancelled
                    && !mutation_in_progress.load(std::sync::atomic::Ordering::Acquire)
                {
                    std::task::Poll::Ready(Err(crate::tools::sandboxing::ToolError::Denied(
                        "apply_patch cancelled before mutation".to_string(),
                    )))
                } else {
                    result
                }
            })
            .await
            .map(|result| result.output)
        };
        let (mut out, delta) = match out {
            Ok(output) => (Ok(output.exec_output), Some(output.delta)),
            Err(_)
                if req.cancellation_token.is_cancelled()
                    && (!runtime.committed_delta().is_empty()
                        || !runtime.committed_delta().is_exact()) =>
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
                (Ok(output), Some(runtime.committed_delta().clone()))
            }
            Err(error) => (Err(error), Some(runtime.committed_delta().clone())),
        };
        let mut workspace_bridges = Vec::new();
        let mut event_ctx = ToolEventCtx::new(
            tool_ctx.session.as_ref(),
            tool_ctx.turn.as_ref(),
            &tool_ctx.call_id,
            tracker.as_ref(),
        );
        use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
        let terminal_failure = if req.cancellation_token.is_cancelled() {
            Some(ToolFailure::new(ToolFailureCode::Cancelled, "Patch operation was cancelled; cancellation is not rollback."))
        } else if let Err(crate::tools::sandboxing::ToolError::ApprovalRefused(failure)) = &out {
            Some(failure.as_ref().clone())
        } else if matches!(&out,
            Err(crate::tools::sandboxing::ToolError::Denied(_)) |
            Err(crate::tools::sandboxing::ToolError::Codex(codex_protocol::error::CodexErr::Sandbox(
                codex_protocol::error::SandboxErr::Denied { .. }
            )))
        ) {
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
        let local_ledger = req.turn_environment.environment_id == "local"
            && tool_ctx.turn.file_system_sandbox_policy().has_full_disk_read_access()
            && tool_ctx.turn.file_system_sandbox_policy().has_full_disk_write_access()
            && codex_sandboxing::retrieval_fixture().is_none();
        let home = tool_ctx.turn.config.codex_home.as_path();
        let owner = tool_ctx.session.thread_id.to_string();
        if local_ledger {
            let parent = tool_ctx.turn.session_source.parent_thread_id().map(|id| id.to_string())
                .or_else(|| {
                    std::env::var("CODEX_THREAD_ID").ok()
                        .and_then(|value| codex_protocol::ThreadId::from_string(&value).ok())
                        .map(|id| id.to_string())
                        .filter(|id| id != &owner)
                });
            match workspace::record(home, &owner, parent, &tool_ctx.turn.sub_id, runtime.committed_delta()).await {
                Ok(bridges) => workspace_bridges = bridges,
                Err(error) => tracing::warn!(target: super::APPLY_PATCH_TRACE_TARGET, %error, "workspace journal unavailable; no ownership inferred"),
            }
        }
        // Disjoint patches can finish concurrently on the same turn tracker.
        event_ctx.workspace_bridges = &workspace_bridges;
        let mut result = emitter.finish(event_ctx, out, delta.as_ref()).await;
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
        match result {
            Ok(text) => {
                let mut output = ApplyPatchToolOutput::from_delta(
                    text,
                    true,
                    receipt_delta,
                    tool_ctx.call_id.clone(),
                    Some(req.turn_environment.environment_id.clone()),
                );
                if !req.cancellation_token.is_cancelled()
                    && let Some(note) = javascript_literal_note(&req.action, receipt_delta)
                {
                    output.diagnostics.push(note);
                }
                output.diagnostics.extend(reedit);
                Ok(output)
            }
            Err(FunctionCallError::RespondToModel(text)) => {
                let replayable = parsed.as_ref().is_some_and(|args| {
                    super::retries::validate_retry_hunks(&args.hunks).is_ok()
                });
                // A receipt replays its revision guards, so a stale guard
                // needs a fresh reconciled patch instead.
                let retry = (!runtime.revision_guard_mismatch()
                    && replayable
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
                                &req.turn_environment.environment_id,
                                &req.turn_environment.owner_id(),
                                &req.action.cwd,
                                runtime.committed_delta(),
                                None,
                            )
                    })
                    .flatten();
                let failure = terminal_failure.unwrap_or_else(||
                    codex_protocol::tool_failure::ToolFailure::new(
                        codex_protocol::tool_failure::ToolFailureCode::Failed,
                        "Patch failed; inspect the retained diagnostic and committed receipt.",
                    ));
                let mut text = text;
                if local_ledger {
                    for path in file_paths_for_action(&req.action).iter().take(8) {
                        if let Ok(path) = path.to_abs_path()
                            && let Some(activity) = workspace::read_activity(home,path.as_path(),&owner).await {
                            text.push_str(&format!("\nworkspace_activity {}: {activity}",path.as_path().display()));
                        }
                    }
                }
                Ok(ApplyPatchToolOutput::from_delta(
                    text,
                    false,
                    receipt_delta,
                    tool_ctx.call_id.clone(),
                    Some(req.turn_environment.environment_id.clone()),
                )
                .with_retry(retry)
                .with_patch_mismatch(runtime.patch_mismatch())
                .with_failure(failure))
            }
            Err(error) => Err(error),
        }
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
