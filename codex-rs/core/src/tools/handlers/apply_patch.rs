//! Coordinate patch admission, retry ownership and execution.
mod architecture_note;
mod conflict;
pub(super) mod execution;
mod literal_review;
pub(crate) mod operations;
pub(super) mod policy;
mod preview;
mod publication;
pub(crate) mod retries;
mod workspace_admission;

const INVERSION_REWRITTEN_BY_HOOK: &str =
    "workspace inversion cannot be rewritten by a hook; regenerate the guarded plan";
const RETRY_GUARDS_CHANGED_BY_HOOK: &str =
    "retained retry hook must preserve the original revision guards; submit a fresh reconciled patch to change them";
const APPLY_PATCH_TRACE_TARGET: &str = module_path!();

fn reused_preflight_failure(call_id: impl std::fmt::Display) -> String {
    format!(
        "\nReused confirmed no-effect preflight failure from call {call_id}: patch semantics, source revision and engine context match. Use the retained Retry Patch receipt for intentional re-verification."
    )
}

pub(crate) use architecture_note::ARCHITECTURE_CHANGE;
pub(crate) use architecture_note::ManifestEdits;
use execution::run_owned_patch;
use policy::local_file_paths;
pub(crate) use crate::tools::handlers::apply_patch::publication::publication_refusal;

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::FunctionCallError;
use crate::apply_patch;
use crate::apply_patch::convert_apply_patch_to_protocol;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::events::PatchEvents;
use codex_tools::builtin_specs::create_apply_patch_freeform_tool;
use crate::tools::handlers::resolve_tool_environment;
use crate::tools::handlers::updated_hook_command;
use crate::tools::handlers::unsupported_payload;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;
use codex_apply_patch::Hunk;
use codex_code_mode::PATCH_VERIFICATION_FAILED;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
pub(super) use preview::PatchPreview;
use conflict::other_writers_note;
use conflict::read_snapshot_note;
use preview::convert_apply_patch_hunks_to_protocol;
use workspace_admission::PATCH_WORKSPACE_CANCELLED;
use workspace_admission::PatchWorkspaceWaitError;
use workspace_admission::acquire_patch_workspace;
use workspace_admission::native_addition_paths;
use workspace_admission::patch_workspace_busy;
use workspace_admission::patch_workspace_cancelled;
use crate::workspace_operation_gate::AdmissionRefusal;

/// Handles freeform `apply_patch` requests and applies verified patches.
#[derive(Default)]
pub struct ApplyPatchHandler;

/// Extracts the raw patch text used as the command-shaped hook input for apply_patch.
fn apply_patch_payload_command(payload: &ToolPayload) -> Option<String> {
    match payload {
        ToolPayload::Custom { input } => Some(input.clone()),
        _ => None,
    }
}

fn unsupported_patch_payload() -> FunctionCallError {
    FunctionCallError::RespondToModel(unsupported_payload("apply_patch"))
}

// Before parsing there is no manifest. Once the environment is ready use the
// unattempted endpoints. Cancellation and fatal errors stay with their owners.
fn project_patch_error(
    error: FunctionCallError,
    cancellation: &tokio_util::sync::CancellationToken,
    delta: &codex_apply_patch::AppliedPatchDelta,
    operation_id: String,
) -> Result<ApplyPatchToolOutput, FunctionCallError> {
    let (text, failure) = match error {
        FunctionCallError::Structured(failure) if !cancellation.is_cancelled() => {
            (failure.message.clone(), Some(*failure))
        }
        FunctionCallError::RespondToModel(text) if !cancellation.is_cancelled() => (text, None),
        error => return Err(error),
    };
    let output = ApplyPatchToolOutput::from_delta(text, false, delta, operation_id);
    Ok(match failure {
        Some(failure) => output.with_failure(failure),
        None => output,
    })
}

impl ToolExecutor<ToolInvocation> for ApplyPatchHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("apply_patch")
    }

    fn spec(&self) -> ToolSpec {
        create_apply_patch_freeform_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, mut invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Custom { input } = &invocation.payload else {
                return Err(unsupported_patch_payload());
            };
            let original = input.clone();
            let (declared_id, patch) = operations::split(input)?;
            let is_declared = declared_id.is_some();
            let operation_id = declared_id.unwrap_or_else(|| invocation.call_id.clone());
            let binding =
                operations::binding(original, &invocation.step_context.environments);
            let home = invocation.step_context.turn.config.codex_home.clone();
            let thread = invocation.session.thread_id.to_string();
            let id = operation_id.clone();
            let terminal_tasks = invocation.session.terminal_tasks.clone();
            let handler = Self;
            // The tracked owner holds the reservation from admission through
            // filesystem finalization and the durable receipt write.
            let timing = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing();
            let operation = async move {
                let admission = tokio::task::spawn_blocking(move || operations::begin(&home, &thread, &id, binding))
                    .await.map_err(|e| FunctionCallError::Fatal(format!("Patch operation admission failed: {e}")))??;
                let operation = match admission {
                    operations::Admission::Recovered(mut receipt) => {
                        receipt["historical_receipt"] = serde_json::json!(true);
                        receipt["current_freshness_verified"] = serde_json::json!(false);
                        let success = receipt["success"].as_bool();
                        return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(receipt, success)
                            .with_code_mode_failure_as_data()));
                    }
                    operations::Admission::New(operation) => operation,
                };
                invocation.payload = ToolPayload::Custom { input: patch };
                let cancellation = invocation.cancellation_token.clone();
                let mut cancelled_waiting_for_workspace = false;
                let checkpoint = operation.native_checkpoint(operation_id.clone());
                let mut result = handler
                    .handle_call(invocation, &mut cancelled_waiting_for_workspace, checkpoint)
                    .await
                    .or_else(|error| {
                        project_patch_error(error, &cancellation, &Default::default(), operation_id.clone())
                    });
                let receipt = match &mut result {
                    Ok(output) => {
                        output.operation_id = operation_id;
                        if is_declared {
                            output.bind_to_declared_operation();
                        }
                        Some(output.structured_result())
                    }
                    Err(_) if cancelled_waiting_for_workspace => {
                        // No workspace permit was acquired, so no file mutation
                        // was possible. Preserve the live cancellation result.
                        let no_effect = ApplyPatchToolOutput::from_delta(
                            PATCH_WORKSPACE_CANCELLED.to_string(),
                            false,
                            &Default::default(),
                            operation_id,
                        ).with_failure(patch_workspace_cancelled());
                        Some(no_effect.structured_result())
                    }
                    Err(_) => None,
                };
                if let Some(receipt) = receipt {
                    tokio::task::spawn_blocking(move || operation.finish(&receipt)).await
                        .map_err(|e| FunctionCallError::Fatal(format!("Patch receipt owner failed: {e}")))??;
                }
                // The patch is settled and has given back the workspace: others need not wait for advice.
                if let Ok(output) = &mut result {
                    let edits = std::mem::take(&mut output.manifest_edits);
                    let note = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => None,
                        note = architecture_note::architecture_note(edits) => note,
                    };
                    output.diagnostics.extend(note);
                }
                result.map(boxed_tool_output)
            };
            terminal_tasks.spawn(async move {
                match timing {
                    Some(timing) => crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing(timing, operation).await,
                    None => operation.await,
                }
            }).await.map_err(|e| FunctionCallError::Fatal(format!("Patch operation owner failed: {e}")))?
        })
    }
}

impl ApplyPatchHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
        cancelled_waiting_for_workspace: &mut bool,
        checkpoint: operations::NativeCheckpoint,
    ) -> Result<ApplyPatchToolOutput, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            tracker,
            call_id,
            tool_name,
            payload,
            cancellation_token,
            source,
            ..
        } = invocation;
        let nested_deadline = source.nested_deadline();
        let turn = Arc::clone(&step_context.turn);

        let ToolPayload::Custom { input: patch_input } = payload else {
            return Err(unsupported_patch_payload());
        };
        let retry = if retries::is_retry(&patch_input) {
            Some(
                session
                    .services
                    .retained_patches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .prepare(&patch_input)
                    .map_err(FunctionCallError::RespondToModel)?,
            )
        } else {
            None
        };
        let (retry_id, retry_cwd, parsed) = match retry {
            Some(retry) => (Some(retry.id), Some(retry.cwd), Ok(retry.args)),
            None => (None, None, codex_apply_patch::parse_patch(&patch_input)),
        };
        let args = match parsed {
            Ok(args) => args,
            Err(parse_error) => {
                session.services.session_telemetry.counter(
                    "codex.apply_patch.verification_failed",
                    1,
                    &[("failure_kind", "parse")],
                );
                return Err(FunctionCallError::structured(crate::tools::runtimes::apply_patch::patch_failure(
                    &codex_apply_patch::ApplyPatchError::ParseError(parse_error),
                )));
            }
        };
        let files_requested = args
            .hunks
            .iter()
            .map(Hunk::source_path)
            .collect::<BTreeSet<_>>()
            .len() as i64;
        let chunks_requested = args
            .hunks
            .iter()
            .map(|hunk| match hunk {
                // A whole-file add/delete or a move without a text chunk is one operation.
                Hunk::UpdateFile { chunks, .. } => chunks.len().max(1) as i64,
                _ => 1,
            })
            .sum();
        let retained_input = args.patch.clone();
        let requested_hunks = args.hunks.clone();

        let cancellation = cancellation_token.clone();
        let mut unattempted = codex_apply_patch::AppliedPatchDelta::default();
        let result = async {
            let turn_environment = crate::tools::handlers::wait_for_observed_tool_environment(
                &step_context.environments,
                &cancellation_token,
            ).await?;
            let Some(turn_environment) = turn_environment.as_ref()
            else {
                return Err(FunctionCallError::RespondToModel(
                    "apply_patch requires an execution environment.".to_string(),
                ));
            };
            unattempted = codex_apply_patch::AppliedPatchDelta::unattempted(&requested_hunks, turn_environment.cwd());
            // The router's gate refuses an unauthorized apply_patch before this
            // handler but cannot see the environment. Ask the patch owner once it
            // is ready, before the workspace wait, verification, safety assessment
            // or approval can decide the call first.
            let refusal_ctx = ToolCtx {
                session: session.clone(),
                turn: turn.clone(),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
            };
            if let Some(refusal) =
                ApplyPatchRuntime::assignment_refusal(&refusal_ctx).await
            {
                return Err(FunctionCallError::structured(refusal));
            }
            tracker.lock().await.observe_patch_cwd(turn_environment.native_cwd());
            if retry_cwd.as_ref().is_some_and(|cwd| cwd != turn_environment.cwd()) {
                return Err(FunctionCallError::RespondToModel(
                    "retained patch belongs to a different working directory".into(),
                ));
            }
            // Code Mode provides the complete native argument after evaluation.
            // Preview its parsed hunks before verification or mutation; never
            // parse the outer script or replay a patch just to emit progress.
            let preview = if !cancellation_token.is_cancelled()
                && !args.hunks.is_empty()
                && args.patch.len() <= codex_mcp::event_queue::MAX_EVENT_BYTES
            {
                let preview = PatchPreview {
                    session: Arc::clone(&session),
                    turn_id: turn.sub_id.clone(),
                    call_id: call_id.clone(),
                    started: false,
                };
                preview.publish(convert_apply_patch_hunks_to_protocol(&args.hunks));
                Some(preview)
            } else {
                None
            };
            let fs = turn_environment.environment.get_filesystem();
            // Dependency tracking is advisory. A patch that no single checkout
            // owns is still an ordinary patch under the normal permission checks.
            let checkout = match crate::tools::source_path_repair::checkout_for_admission(
                &args.hunks, turn_environment.cwd(), &cancellation_token,
            ).await {
                Ok(checkout) => checkout,
                Err(_) if cancellation_token.is_cancelled() => {
                    *cancelled_waiting_for_workspace = true;
                    return Err(FunctionCallError::from(PatchWorkspaceWaitError::Cancelled));
                }
                Err(reason) => {
                    tracing::debug!(reason, "patch is not tracked for dependency reconciliation");
                    None
                }
            };
            let owner = checkout.as_ref().and_then(|checkout| checkout.workspace_override());
            // A cross-checkout edit still resolves relative headers against the
            // original cwd, so name its files from there and not from the owner.
            let additions = native_addition_paths(&args.hunks).map(|paths| paths.into_iter()
                .map(|path| turn_environment.native_cwd().as_path().join(path)).collect::<Vec<_>>());
            let workspace_operation_permit = match acquire_patch_workspace(
                owner.unwrap_or_else(|| turn_environment.native_cwd()),
                additions.as_deref(),
                &cancellation_token,
                &turn.turn_timing_state,
                crate::scoped_workspace_gate::WorkspaceGateCall {
                    tool_name: tool_name.to_string(),
                    call_id: call_id.clone(),
                },
                nested_deadline,
            )
            .await
            {
                Ok(permit) => permit,
                // Keep the text: sending it again costs the model as much as writing it did. A retry is
                // kept as it was submitted, with its amendments, so it gets an id of its own.
                Err(PatchWorkspaceWaitError::Admission(AdmissionRefusal::Busy(message) | AdmissionRefusal::Unanswered(message)))
                    if retry_id.is_some() || retries::can_offer_retry(&requested_hunks, false) =>
                {
                    let kept = match &retry_id {
                        Some(id) => session.services.retained_patches.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .rotate(id, &retained_input).map_err(FunctionCallError::RespondToModel)?,
                        None => session.services.retained_patches.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(&retained_input, turn_environment.cwd(), &Default::default(), None),
                    };
                    let failure = patch_workspace_busy(message, kept.is_some());
                    return Ok(ApplyPatchToolOutput::from_delta(
                        failure.message.clone(), false, &unattempted, call_id.clone(),
                    ).with_retry(kept).with_failure(failure));
                }
                Err(error) => {
                    *cancelled_waiting_for_workspace = matches!(error, PatchWorkspaceWaitError::Cancelled);
                    return Err(error.into());
                }
            };
            workspace_operation_permit.set_phase(crate::scoped_workspace_gate::OperationPhase::PatchVerification);
            if let Some(id) = &retry_id {
                session.services.retained_patches.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .consume(id).map_err(FunctionCallError::RespondToModel)?;
            }
            let failure_context = || turn_environment.cwd().to_string();
            // Ordinary cold successful patches do not render/hash a second
            // copy of their payload merely to populate a failure-only cache.
            let has_failures = retry_id.is_none() && session.services.retained_patches.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).has_failures();
            let failure_key = has_failures.then(||
                retries::failure_key(&args, &failure_context())).flatten();
            // An explicit retained Retry Patch intentionally re-verifies, even
            // without amendments. Hooks and workspace admission ran normally.
            let prior = if retry_id.is_none() {
                failure_key.as_deref().and_then(|key| session.services.retained_patches.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner).prior_failure(key))
            } else { None };
            let mut reused_failure = None;
            if let Some(prior) = prior
                && let Some(hunk) = args.hunks.first()
                && let Ok(path) = hunk.resolve_path(turn_environment.cwd())
                && fs.canonicalize(&path).await.ok()
                    .is_some_and(|path| path.to_string() == prior.mismatch.canonical_path)
                && fs.get_metadata(&path).await.ok()
                    .is_some_and(|metadata| metadata.is_file && metadata.size <= 8 * 1024 * 1024)
                && let Ok(Some(digest)) = fs.checksum_file(&path).await
                && digest.file_bytes <= 8 * 1024 * 1024
                && digest.sha256 == prior.mismatch.current_content_sha256
            {
                reused_failure = Some(prior);
            }
            let failure_was_reused = reused_failure.is_some();
            let repeated_note = reused_failure.as_ref().map(|prior| reused_preflight_failure(&prior.call_id)).unwrap_or_default();
            let verified = match reused_failure {
                Some(prior) => Err(
                    codex_apply_patch::ApplyPatchError::PatchContextMismatch(prior.mismatch)),
                None => codex_apply_patch::verify_apply_patch_args(
                    args, turn_environment.cwd(), fs.as_ref(), crate::tools::read_revisions::find,
                ).await,
            };
            match verified {
                Ok(changes) => {
                    let (changes, reconciliation) = crate::tools::source_path_repair::prepare(
                        changes, &refusal_ctx, turn_environment, &cancellation_token, checkout,
                        &workspace_operation_permit,
                    ).await.map_err(FunctionCallError::structured)?;
                    changes.check_publications(publication_refusal).await
                        .map_err(publication::refused_publication)?;
                    let file_paths =
                        local_file_paths(&changes, turn_environment.cwd())
                        .map_err(|error| {
                            crate::tools::handlers::argument_refusal(
                                format!("apply_patch changes local files only: {error}"), "apply_patch_path",
                            )
                        })?;
                    let apply = apply_patch::assess_apply_patch(&turn, changes)?;
                    session.services.agents_md_manager.check_nested_patch(
                        &turn.config,
                        turn_environment,
                        &step_context.nested_agents_md,
                        &file_paths,
                        &cancellation_token,
                    ).await?;
                    let changes = convert_apply_patch_to_protocol(&apply.action);
                    let events = PatchEvents {
                        changes: changes.clone(),
                        auto_approved: apply.auto_approved,
                        environment: turn_environment.clone(),
                    };
                    workspace_operation_permit.set_phase(crate::scoped_workspace_gate::OperationPhase::PatchExecution);
                    let req = ApplyPatchRequest {
                        native_checkpoint: checkpoint,
                        workspace_lease: Arc::new(workspace_operation_permit),
                        cancellation_token,
                        turn_environment: turn_environment.clone(),
                        action: apply.action,
                        file_paths,
                        changes,
                        exec_approval_requirement: apply.exec_approval_requirement,
                    };
                    let (edited, cancellation) = (req.file_paths.clone(), req.cancellation_token.clone());
                    crate::tools::source_graph::prepare(&edited);
                    let mut output = run_owned_patch(req, refusal_ctx, Some(tracker), events, reconciliation, preview).await?;
                    if output.success {
                        output.diagnostics.extend(crate::tools::source_graph::after_patch(session.as_ref(), &edited, std::mem::take(&mut output.rust_edits), &cancellation).await);
                        crate::tools::handlers::code_graph::drop_rows_reported_as_undeclared(&mut output.diagnostics);
                    }
                    Ok(output)
                }
                Err(parse_error) => {
                    if !failure_was_reused
                        && matches!(&parse_error, codex_apply_patch::ApplyPatchError::PatchContextMismatch(_))
                    {
                        let key = failure_key.or_else(|| codex_apply_patch::parse_patch(&retained_input).ok()
                            .and_then(|args| retries::failure_key(&args, &failure_context())));
                        if let Some(key) = key {
                            session.services.retained_patches.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .retain_failure(key, &parse_error, &call_id);
                        }
                    }
                    session.services.session_telemetry.counter(
                        "codex.apply_patch.verification_failed",
                        1,
                        &[(
                            "failure_kind",
                            crate::tools::runtimes::apply_patch::patch_failure_kind(&parse_error),
                        )],
                    );
                    // A multi-conflict preflight carries the same typed
                    // mismatches as a single one, so its retry receipt names
                    // the observed source too instead of leaving the model to
                    // re-read the file in a separate request.
                    let mismatches = parse_error.context_mismatches();
                    let mismatch = mismatches.first();
                    // A chained update sees an earlier hunk's in-memory result,
                    // not a filesystem revision. Keep that distinction on the
                    // retry receipt as well as the primary conflict diagnostic.
                    let observed_source = mismatch.map(|first| serde_json::json!({
                        "path": first.canonical_path, "sha256": first.current_content_sha256,
                        "hunk": first.hunk_ordinal, "chunk": first.chunk_ordinal,
                        "edits_result_of_hunk": first.edits_result_of_hunk,
                        "conflicts_omitted": mismatches.len().saturating_sub(16),
                        "conflicts": mismatches.iter().take(16).map(|mismatch| serde_json::json!({
                            "path": mismatch.canonical_path, "sha256": mismatch.current_content_sha256,
                            "hunk": mismatch.hunk_ordinal, "chunk": mismatch.chunk_ordinal,
                            "kind": mismatch.kind,
                            "edits_result_of_hunk": mismatch.edits_result_of_hunk,
                        })).collect::<Vec<_>>(),
                    }));
                    let retry = retries::can_offer_retry(&requested_hunks, parse_error.is_revision_guard_mismatch()).then(|| {
                        session.services.retained_patches.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(&retained_input, turn_environment.cwd(), &Default::default(), observed_source)
                    }).flatten();

                    let mut read_note =
                        read_snapshot_note(&session, mismatches).await;
                    if parse_error.is_revision_guard_mismatch() {
                        let files = requested_hunks.iter()
                            .filter_map(|hunk| hunk.resolve_path(turn_environment.cwd()).ok()).collect::<Vec<_>>();
                        read_note.push_str(&other_writers_note(
                            turn.config.codex_home.as_path(), &session.thread_id.to_string(), files,
                        ).await);
                    }
                    let rejected = codex_apply_patch::AppliedPatchDelta::rejected(
                        &requested_hunks, turn_environment.cwd(), &parse_error,
                    );
                    Ok(ApplyPatchToolOutput::from_delta(
                        format!("{PATCH_VERIFICATION_FAILED}{parse_error}{read_note}{repeated_note}"), false,
                        &rejected, call_id.clone(),
                    ).with_retry(retry).with_patch_mismatch(mismatch)
                        .with_failure(crate::tools::runtimes::apply_patch::patch_failure(&parse_error))
                    )
                }
            }
        }
        .await;
        let outcome = if cancellation.is_cancelled() {
            "cancelled"
        } else if result
            .as_ref()
            .is_ok_and(codex_tools::ToolOutput::success_for_logging)
        {
            "success"
        } else {
            "failed"
        };
        for (name, value) in [
            ("codex.apply_patch.files_requested", files_requested),
            ("codex.apply_patch.chunks_requested", chunks_requested),
        ] {
            session
                .services
                .session_telemetry
                .histogram(name, value, &[("outcome", outcome)]);
        }
        result.or_else(|error| {
            project_patch_error(error, &cancellation, &unattempted, call_id)
        })
    }
}

impl CoreToolRuntime for ApplyPatchHandler {
    fn reported_effects_action(&self, result: &serde_json::Value) -> Option<&'static str> {
        (result["changes_exact"] == true && result["changes"].is_array())
            .then_some(crate::tools::parallel::REUSE_COMMITTED_RESULT)
    }

    fn native_addition_paths(&self, payload: &ToolPayload) -> Option<Vec<PathBuf>> {
        // Some(empty) identifies a mutator with no safe narrow footprint;
        // it must not be mistaken for a non-workspace parallel tool.
        Some(
            (|| {
                let ToolPayload::Custom { input } = payload else {
                    return None;
                };
                let (_, patch) = operations::split(input).ok()?;
                let args = codex_apply_patch::parse_patch(&patch).ok()?;
                native_addition_paths(&args.hunks)
            })()
            .unwrap_or_default(),
        )
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        true
    }

    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::NestedRuntime
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Custom { .. })
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
    ) -> Option<HookToolName> {
        matches!(payload, ToolPayload::Custom { .. }).then(HookToolName::apply_patch)
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let tool_name = self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?;
        let mut command = apply_patch_payload_command(&invocation.payload)?;
        let (operation_id, patch) = operations::split(&command).ok()?;
        if retries::is_retry(&patch)
            && let Ok(retry) = invocation
                .session
                .services
                .retained_patches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .prepare(&patch)
        {
            command = operations::with_id(&retry.args.patch, operation_id.as_deref()).ok()?;
        }
        Some(PreToolUsePayload {
            tool_name,
            tool_input: serde_json::json!({ "command": command }),
        })
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Custom { .. }).then(HookToolName::apply_patch)
    }

    fn with_updated_hook_input(
        &self,
        mut invocation: ToolInvocation,
        updated_input: serde_json::Value,
    ) -> Result<ToolInvocation, FunctionCallError> {
        let updated = updated_hook_command(&updated_input)?;
        let original = apply_patch_payload_command(&invocation.payload).unwrap_or_default();
        let (operation_id, original_patch) = operations::split(&original)?;
        let command = operations::with_id(updated, operation_id.as_deref())?;
        let (_, patch) = operations::split(&command)?;
        let check_inverse = |args: &codex_apply_patch::ApplyPatchArgs| {
            if args.patch != patch && args.revision_guards.iter().any(|guard| guard.endpoint.is_some()) {
                return Err(FunctionCallError::RespondToModel(INVERSION_REWRITTEN_BY_HOOK.into()));
            }
            Ok(())
        };
        if retries::is_retry(&original_patch) {
            let updated_guards = {
                let args = codex_apply_patch::parse_patch(&patch)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                retries::validate_retry_hunks(&args.hunks)
                    .map_err(|reason| FunctionCallError::RespondToModel(reason.into()))?;
                args.revision_guards
            };
            let mut retained = invocation
                .session
                .services
                .retained_patches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let retry = retained.prepare(&original_patch)
                .map_err(FunctionCallError::RespondToModel)?;
            check_inverse(&retry.args)?;
            // Hooks can add or reorder preconditions, but not remove any of
            // the path/revision pairs carried by the retained retry.
            fn guard_key(guard: &codex_apply_patch::FileRevisionGuard) -> (&Path, Option<&str>, Option<&str>, Option<&str>) {
                (
                    guard.path.as_path(),
                    guard.expected_sha256.as_ref().map(codex_apply_patch::SourceHashRef::as_str),
                    guard.endpoint.as_ref().map(codex_utils_path_uri::PathUri::as_str),
                    guard.object.as_deref(),
                )
            }
            let updated_guard_keys = updated_guards.iter().map(guard_key).collect::<BTreeSet<_>>();
            if !retry
                .args
                .revision_guards
                .iter()
                .all(|guard| updated_guard_keys.contains(&guard_key(guard)))
            {
                return Err(FunctionCallError::RespondToModel(RETRY_GUARDS_CHANGED_BY_HOOK.into()));
            }
            let environment = resolve_tool_environment(
                &invocation.step_context.environments,
            )?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel("retained patch environment is not ready".into())
            })?;
            if environment.cwd() != &retry.cwd {
                return Err(FunctionCallError::RespondToModel(
                    "retained patch working directory changed".into(),
                ));
            }
            let receipt = retained
                .replace_after_hook(&retry.id, &patch, &invocation.call_id)
                .map_err(FunctionCallError::RespondToModel)?;
            #[expect(
                clippy::expect_used,
                reason = "replace_after_hook returns the string patch_id created by retain"
            )]
            let id = receipt["patch_id"]
                .as_str()
                .expect("retained replacement id");
            invocation.payload = ToolPayload::Custom {
                input: operations::with_id(&retries::retry_input(id, ""), operation_id.as_deref())?,
            };
            drop(retained);
            return Ok(invocation);
        }
        if original_patch != patch && original_patch.contains(codex_apply_patch::GUARD_ENDPOINT_FIELD)
            && let Ok(args) = codex_apply_patch::parse_patch(&original_patch)
        {
            check_inverse(&args)?;
        }
        invocation.payload = match invocation.payload {
            ToolPayload::Custom { .. } => ToolPayload::Custom {
                input: command,
            },
            payload => payload,
        };
        Ok(invocation)
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        Some(PostToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_use_id: invocation.call_id.clone(),
            tool_input: serde_json::json!({
                "command": apply_patch_payload_command(&invocation.payload)?,
            }),
            tool_response,
        })
    }
}
