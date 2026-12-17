use std::collections::BTreeSet;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::FunctionCallError;
use crate::apply_patch;
use crate::apply_patch::convert_apply_patch_to_protocol;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::events::ToolEmitter;
use crate::tools::events::ToolEventCtx;
use crate::tools::handlers::apply_granted_turn_permissions;
use crate::tools::handlers::apply_patch_retries;
use crate::tools::handlers::apply_patch_operations;
use crate::tools::handlers::apply_patch_spec::create_apply_patch_freeform_tool;
use crate::tools::handlers::resolve_tool_environment;
use crate::tools::handlers::updated_hook_command;
use crate::tools::hook_names::HookToolName;
use crate::tools::orchestrator::OrchestratorRunResult;
use crate::tools::orchestrator::ToolOrchestrator;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntimeOutput;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_exec_server::ExecutorFileSystem;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyUpdatedEvent;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

/// Handles freeform `apply_patch` requests and routes verified patches to the
/// selected environment filesystem.
#[derive(Default)]
pub struct ApplyPatchHandler;

// A vendor directory, a caller's provenance claim, or a digest supplied in
// the patch is not evidence. Match the final bytes to a regular member of an
// independently pinned archive, and only for one create-only write. Updates,
// moves, test launches, and all other permissions retain their normal rules.
async fn preserves_pinned_upstream(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> bool {
    const COMMIT: &str = "3acc79c0c841844675bc53a605922dbfc441e750";
    const ARCHIVE_SHA256: &str = "f2893d0562f9445fb2510f84ead290919f80b978e38432d91615b70f5033bf41";
    const MAX_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;

    let Some((path, ApplyPatchFileChange::Add { content })) = action.changes().iter().next()
    else {
        return false;
    };
    if !action.is_single_creation(path, content) || content.len() > MAX_ARCHIVE_BYTES {
        return false;
    }
    let Some((archive, member)) = action.cwd.ancestors().find_map(|root| {
        let upstream = root.join("third_party/cargo").ok()?;
        if !path.starts_with(&upstream) {
            return None;
        }
        let mut components = Vec::new();
        for part in path.ancestors().take_while(|part| part != &upstream) {
            let name = part.basename()?;
            if name.is_empty() || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\', ':'])
            {
                return None;
            }
            components.push(name);
        }
        components.reverse();
        let member = format!("cargo-{COMMIT}/{}", components.join("/"));
        let archive = root.join(&format!(".scratch/cargo-{COMMIT}.tar.gz")).ok()?;
        Some((archive, member))
    }) else {
        return false;
    };
    let Ok(Some(bytes)) = fs.read_file_bounded(&archive, MAX_ARCHIVE_BYTES, Some(sandbox)).await
    else {
        return false;
    };
    let expected = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        if hex::encode(Sha256::digest(&bytes)) != ARCHIVE_SHA256 {
            return false;
        }
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let Ok(entries) = archive.entries() else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            if entry.path_bytes().as_ref() != member.as_bytes() {
                continue;
            }
            if !entry.header().entry_type().is_file() || entry.size() != expected.len() as u64 {
                return false;
            }
            let mut source = Vec::new();
            return entry
                .take(expected.len() as u64)
                .read_to_end(&mut source)
                .is_ok()
                && source == expected;
        }
        false
    }).await.unwrap_or(false)
}

async fn refuse_test_creation(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> Result<(), FunctionCallError> {
    use codex_shell_command::validation::source_declares_test;

    let creates_test = action.changes().iter().any(|(path, change)| match change {
        ApplyPatchFileChange::Add { content } => source_declares_test(&path.to_string(), content),
        ApplyPatchFileChange::Update { unified_diff, move_path, new_content } => {
            let name = move_path.as_ref().unwrap_or(path).to_string();
            if move_path.is_some()
                && !source_declares_test(&path.to_string(), new_content)
                && source_declares_test(&name, new_content)
            {
                return true;
            }
            let mut removed = Vec::new();
            let mut added = Vec::new();
            for line in unified_diff.lines() {
                if line.starts_with("+++") || line.starts_with("---") {
                    continue;
                }
                if let Some(line) = line.strip_prefix('-')
                    && source_declares_test(&name, line)
                {
                    removed.push(line.trim());
                } else if let Some(line) = line.strip_prefix('+')
                    && source_declares_test(&name, line)
                {
                    added.push(line.trim());
                }
            }
            added.into_iter().any(|line| {
                if let Some(index) = removed.iter().position(|prior| *prior == line) {
                    removed.swap_remove(index);
                    false
                } else {
                    true
                }
            })
        }
        ApplyPatchFileChange::Delete { .. } => false,
    });
    if creates_test && !preserves_pinned_upstream(action, fs, sandbox).await {
        return Err(FunctionCallError::RespondToModel(
            "Full .5 prohibits creating test-framework code.".into(),
        ));
    }
    Ok(())
}

fn convert_apply_patch_hunks_to_protocol(hunks: &[Hunk]) -> HashMap<PathBuf, FileChange> {
    let mut changes = HashMap::new();
    for hunk in hunks {
        let path = hunk_source_path(hunk).to_path_buf();
        let change = match hunk {
            Hunk::AddFile { contents, .. } => FileChange::Add {
                content: contents.clone(),
            },
            Hunk::DeleteFile { .. } => FileChange::Delete {
                content: String::new(),
            },
            Hunk::UpdateFile {
                chunks, move_path, ..
            } => FileChange::Update {
                unified_diff: format_update_chunks_for_progress(chunks),
                move_path: move_path.clone(),
                // A parsed progress hunk has no resolved destination identity.
                move_path_uri: None,
            },
        };
        // Repeated in-place updates of one file apply in sequence; preview
        // all of their chunks rather than only the last hunk's.
        if let (
            Some(FileChange::Update {
                unified_diff,
                move_path: None,
                ..
            }),
            FileChange::Update {
                unified_diff: next,
                move_path: None,
                ..
            },
        ) = (changes.get_mut(&path), &change)
        {
            unified_diff.push_str(next);
            continue;
        }
        changes.insert(path, change);
    }
    changes
}

fn hunk_source_path(hunk: &Hunk) -> &Path {
    match hunk {
        Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } | Hunk::UpdateFile { path, .. } => {
            path
        }
    }
}

fn format_update_chunks_for_progress(chunks: &[codex_apply_patch::UpdateFileChunk]) -> String {
    let mut unified_diff = String::new();
    for chunk in chunks {
        match &chunk.change_context {
            Some(context) => {
                unified_diff.push_str("@@ ");
                unified_diff.push_str(context);
                unified_diff.push('\n');
            }
            None => {
                unified_diff.push_str("@@");
                unified_diff.push('\n');
            }
        }
        for line in &chunk.old_lines {
            unified_diff.push('-');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        for line in &chunk.new_lines {
            unified_diff.push('+');
            unified_diff.push_str(line);
            unified_diff.push('\n');
        }
        if chunk.is_end_of_file {
            unified_diff.push_str("*** End of File");
            unified_diff.push('\n');
        }
    }
    unified_diff
}

fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    let mut keys = Vec::new();
    for (path, change) in action.changes() {
        keys.push(path.clone());

        if let ApplyPatchFileChange::Update { move_path, .. } = change
            && let Some(dest) = move_path
        {
            keys.push(dest.clone());
        }
    }

    keys
}

fn write_permissions_for_paths(
    file_paths: &[AbsolutePathBuf],
    file_system_sandbox_policy: &codex_protocol::permissions::FileSystemSandboxPolicy,
    cwd: &AbsolutePathBuf,
) -> Option<AdditionalPermissionProfile> {
    let write_access = file_system_sandbox_policy.prepare_access_with_cwd(cwd.as_path());
    let write_paths = file_paths
        .iter()
        .map(|path| {
            path.parent()
                .unwrap_or_else(|| path.clone())
                .into_path_buf()
        })
        .filter(|path| !write_access.can_write_path(path.as_path()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(AbsolutePathBuf::from_absolute_path)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;

    let permissions = (!write_paths.is_empty()).then_some(AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![]),
            Some(write_paths),
        )),
        ..Default::default()
    })?;

    normalize_additional_permissions(permissions).ok()
}

/// Extracts the raw patch text used as the command-shaped hook input for apply_patch.
fn apply_patch_payload_command(payload: &ToolPayload) -> Option<String> {
    match payload {
        ToolPayload::Custom { input } => Some(input.clone()),
        _ => None,
    }
}

fn validate_retained_retry_hunks(hunks: &[Hunk]) -> Result<(), String> {
    if hunks.iter().any(Hunk::has_exact_anchor) {
        return Err("codex-anchor-exact cannot be used in a retained retry; submit a fresh reconciled patch".into());
    }
    Ok(())
}

fn prepare_retained_retry(
    retained: &apply_patch_retries::RetainedPatches,
    patch: &str,
) -> Result<apply_patch_retries::PreparedRetry, String> {
    let retry = retained.prepare(patch)?;
    validate_retained_retry_hunks(&retry.args.hunks)?;
    Ok(retry)
}


/// Says whether each mismatched file still has the content of this session's
/// latest read_file snapshot of it. Only exact snapshot hashes count: shell
/// reads leave no snapshot, and a hunk that edits an earlier hunk's result has
/// no file content to compare.
async fn read_snapshot_note(
    session: &Session,
    environment: &TurnEnvironment,
    mismatches: &[codex_apply_patch::PatchContextMismatch],
) -> String {
    let mut targets = Vec::<(PathBuf, &str)>::new();
    for mismatch in mismatches {
        let Ok(uri) = PathUri::parse(&mismatch.canonical_path) else {
            continue;
        };
        let path = PathBuf::from(uri.inferred_native_path_string());
        if mismatch.edits_result_of_hunk.is_none() && !targets.iter().any(|(seen, _)| *seen == path)
        {
            targets.push((path, mismatch.current_content_sha256.as_str()));
            if targets.len() == 4 {
                break;
            }
        }
    }
    if targets.is_empty() {
        return String::new();
    }
    let paths = targets
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    let status = session.clone_history().await.read_status_page(
        &paths,
        Some(&environment.environment_id),
        &Default::default(),
    );
    let rows = status["paths"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut note = String::new();
    for ((path, current), row) in targets.iter().zip(rows) {
        // Snapshots are newest first; without recorded recency and source
        // attribution, the first one is not known to be this file's latest.
        let latest = &row["snapshots"][0];
        let Some(read) = latest["source_sha256"].as_str() else {
            continue;
        };
        if latest["observation_recency"] != "recorded" || latest["source_attribution"] != "recorded"
        {
            continue;
        }
        let finding = if read == *current {
            "is unchanged since this session's latest read_file snapshot of it; the patch does not match that content"
        } else {
            "changed after this session's latest read_file snapshot of it"
        };
        note.push_str(&format!("\n{} {finding}.", path.display()));
    }
    note
}


async fn effective_patch_permissions(
    session: &Session,
    turn: &TurnContext,
    approval_scope_id: &str,
    action: &ApplyPatchAction,
    cwd: &PathUri,
) -> std::io::Result<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    let file_paths = file_paths_for_action(action);
    let native_cwd = match cwd.to_abs_path() {
        Ok(native_cwd) => native_cwd,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let granted_permissions = merge_uri_permission_profiles(
        session
            .granted_session_permissions(approval_scope_id)
            .await
            .as_ref(),
        session
            .granted_turn_permissions(approval_scope_id)
            .await
            .as_ref(),
    );
    let granted_permissions = granted_permissions
        .map(AdditionalPermissionProfile::try_from)
        .transpose()?;
    let base_file_system_sandbox_policy = turn.file_system_sandbox_policy();
    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
        &base_file_system_sandbox_policy,
        granted_permissions.as_ref(),
    );
    let native_file_paths = match file_paths
        .iter()
        .map(PathUri::to_abs_path)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(native_file_paths) => native_file_paths,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let effective_additional_permissions = apply_granted_turn_permissions(
        session,
        approval_scope_id,
        native_cwd.as_path(),
        crate::sandboxing::SandboxPermissions::UseDefault,
        write_permissions_for_paths(&native_file_paths, &file_system_sandbox_policy, &native_cwd),
    )
    .await;

    Ok((
        file_paths,
        effective_additional_permissions,
        file_system_sandbox_policy,
    ))
}

fn external_patch_permissions(
    turn: &TurnContext,
    file_paths: Vec<PathUri>,
) -> Option<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    matches!(
        turn.permission_profile(),
        PermissionProfile::External { .. }
    )
    .then(|| {
        (
            file_paths,
            crate::tools::handlers::EffectiveAdditionalPermissions {
                sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
                additional_permissions_uri: None,
                permissions_preapproved: false,
            },
            codex_protocol::permissions::FileSystemSandboxPolicy::external_sandbox(),
        )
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
                return Err(FunctionCallError::RespondToModel(
                    "apply_patch handler received unsupported payload".to_string(),
                ));
            };
            let original = input.clone();
            let (declared_id, patch) = apply_patch_operations::split(input)?;
            let operation_id = declared_id.unwrap_or_else(|| invocation.call_id.clone());
            let binding =
                apply_patch_operations::binding(original, &invocation.step_context.environments);
            let home = invocation.step_context.turn.config.codex_home.clone();
            let thread = invocation.session.thread_id.to_string();
            let id = operation_id.clone();
            let terminal_tasks = invocation.session.terminal_tasks.clone();
            let handler = Self;
            // The tracked owner holds the reservation from admission through
            // filesystem finalization and the durable receipt write.
            terminal_tasks.spawn(async move {
                let admission = tokio::task::spawn_blocking(move || apply_patch_operations::begin(&home, &thread, &id, binding))
                    .await.map_err(|e| FunctionCallError::Fatal(format!("Patch operation admission failed: {e}")))??;
                let operation = match admission {
                    apply_patch_operations::Admission::Recovered(mut receipt) => {
                        receipt["historical_receipt"] = serde_json::json!(true);
                        receipt["current_freshness_verified"] = serde_json::json!(false);
                        let success = receipt["success"].as_bool();
                        return Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(receipt, success)
                            .with_code_mode_failure_as_data()));
                    }
                    apply_patch_operations::Admission::New(operation) => operation,
                };
                invocation.payload = ToolPayload::Custom { input: patch };
                let cancellation = invocation.cancellation_token.clone();
                let mut cancelled_waiting_for_workspace = false;
                let checkpoint = operation.native_checkpoint(operation_id.clone());
                let result = match handler.handle_call(invocation, &mut cancelled_waiting_for_workspace, checkpoint).await {
                    Err(FunctionCallError::Structured(failure)) if !cancellation.is_cancelled() => {
                        Ok(ApplyPatchToolOutput::from_delta(
                            failure.message.clone(), false, &Default::default(), operation_id.clone(), None,
                        ).with_failure(*failure))
                    }
                    Err(FunctionCallError::RespondToModel(text)) if !cancellation.is_cancelled() => {
                        Ok(ApplyPatchToolOutput::from_delta(
                            text,
                            false,
                            &Default::default(),
                            operation_id.clone(),
                            None,
                        ))
                    }
                    result => result,
                };
                let mut result = result;
                let receipt = match &mut result {
                    Ok(output) => {
                        output.operation_id = operation_id;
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
                            None,
                        ).with_failure(patch_workspace_cancelled());
                        Some(no_effect.structured_result())
                    }
                    Err(_) => None,
                };
                if let Some(receipt) = receipt {
                    tokio::task::spawn_blocking(move || operation.finish(&receipt)).await
                        .map_err(|e| FunctionCallError::Fatal(format!("Patch receipt owner failed: {e}")))??;
                }
                result.map(boxed_tool_output)
            }).await.map_err(|e| FunctionCallError::Fatal(format!("Patch operation owner failed: {e}")))?
        })
    }
}

impl ApplyPatchHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
        cancelled_waiting_for_workspace: &mut bool,
        checkpoint: apply_patch_operations::NativeCheckpoint,
    ) -> Result<ApplyPatchToolOutput, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            tracker,
            call_id,
            tool_name,
            payload,
            cancellation_token,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let ToolPayload::Custom { input: patch_input } = payload else {
            return Err(FunctionCallError::RespondToModel(
                "apply_patch handler received unsupported payload".to_string(),
            ));
        };
        let retry = if apply_patch_retries::is_retry(&patch_input) {
            Some(
                prepare_retained_retry(
                    &session
                        .services
                        .retained_patches
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    &patch_input,
                )
                .map_err(FunctionCallError::RespondToModel)?,
            )
        } else {
            None
        };
        let (retry_id, retry_scope, parsed) = match retry {
            Some(retry) => (
                Some(retry.id),
                Some((retry.environment_id, retry.environment_instance, retry.cwd)),
                Ok(retry.args),
            ),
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
            .map(|hunk| match hunk {
                Hunk::AddFile { path, .. }
                | Hunk::DeleteFile { path }
                | Hunk::UpdateFile { path, .. } => path,
            })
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
        let mut response_environment_id = None;
        let result = async {
            // Verify the parsed patch against the selected environment filesystem.
            let turn_environment = crate::tools::handlers::wait_for_observed_tool_environment(
                &step_context.environments,
                &cancellation_token,
            ).await?;
            let Some(turn_environment) = turn_environment.as_ref()
            else {
                return Err(FunctionCallError::RespondToModel(
                    "apply_patch requires a selected execution environment.".to_string(),
                ));
            };
            unattempted = codex_apply_patch::AppliedPatchDelta::unattempted(&requested_hunks, turn_environment.cwd());
            response_environment_id = Some(turn_environment.environment_id.clone());
            // The router's gate refuses an unauthorized apply_patch before this
            // handler but cannot see the selected environment. Ask the patch owner
            // once it is known, before the workspace wait, verification, safety
            // assessment or approval can decide the call first.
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
            tracker.lock().await.observe_environment_scope(turn_environment);
            if retry_scope.as_ref().is_some_and(|(id, instance, cwd)| {
                id != &turn_environment.environment_id
                    || instance != &turn_environment.owner_id()
                    || cwd != turn_environment.cwd()
            }) {
                return Err(FunctionCallError::RespondToModel(
                    "retained patch belongs to a different execution environment or working directory".into(),
                ));
            }
            // Code Mode provides the complete native argument after evaluation.
            // Preview its parsed hunks before verification or mutation; never
            // parse the outer script or replay a patch just to emit progress.
            if !cancellation_token.is_cancelled()
                && !args.hunks.is_empty()
                && args.patch.len() <= codex_mcp::event_queue::MAX_EVENT_BYTES
            {
                session.try_send_live_event(Event {
                    id: turn.sub_id.clone(),
                    msg: EventMsg::PatchApplyUpdated(PatchApplyUpdatedEvent {
                        call_id: call_id.clone(),
                        changes: convert_apply_patch_hunks_to_protocol(&args.hunks),
                    }),
                });
            }
            let fs = turn_environment.environment.get_filesystem();
            let sandbox = codex_file_system::FileSystemSandboxContext::default();
            // Dependency tracking is advisory. A patch that no single checkout
            // owns is still an ordinary patch under the normal permission checks.
            let (checkout, untracked) = match super::source_path_repair::checkout_for_admission(
                &args.hunks, turn_environment.cwd(), &refusal_ctx, &cancellation_token,
            ).await {
                Ok(checkout) => (checkout, false),
                Err(_) if cancellation_token.is_cancelled() => {
                    *cancelled_waiting_for_workspace = true;
                    return Err(FunctionCallError::from(PatchWorkspaceWaitError::Cancelled));
                }
                Err(reason) => {
                    tracing::debug!(reason, "patch is not tracked for dependency reconciliation");
                    (None, true)
                }
            };
            let owner = checkout.as_ref().and_then(|checkout| checkout.workspace_override());
            // A cross-checkout edit still resolves relative headers against
            // the original cwd. Claim the actual owner without a narrow
            // footprint computed relative to the wrong directory.
            let additions = owner.is_none().then(|| native_addition_paths(&args.hunks)).flatten();
            let workspace_operation_permit = match acquire_patch_workspace(
                owner.unwrap_or_else(|| turn_environment.native_cwd()),
                additions.as_deref(),
                &cancellation_token,
                &turn.turn_timing_state,
                crate::scoped_workspace_gate::WorkspaceGateCall {
                    tool_name: tool_name.to_string(),
                    call_id: call_id.clone(),
                },
            )
            .await
            {
                Ok(permit) => permit,
                Err(error) => {
                    *cancelled_waiting_for_workspace = matches!(error, PatchWorkspaceWaitError::Cancelled);
                    return Err(error.into());
                }
            };
            if let Some(id) = &retry_id {
                session.services.retained_patches.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .consume(id).map_err(FunctionCallError::RespondToModel)?;
            }
            let failure_context = || serde_json::json!([
                turn_environment.environment_id, turn_environment.owner_id(),
                turn_environment.cwd(), sandbox,
            ]).to_string();
            // Ordinary cold successful patches do not render/hash a second
            // copy of their payload merely to populate a failure-only cache.
            let has_failures = retry_id.is_none() && session.services.retained_patches.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).has_failures();
            let failure_key = has_failures.then(||
                apply_patch_retries::failure_key(&args, &failure_context())).flatten();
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
                && fs.canonicalize(&path, Some(&sandbox)).await.ok()
                    .is_some_and(|path| path.to_string() == prior.mismatch.canonical_path)
                && fs.get_metadata(&path, Some(&sandbox)).await.ok()
                    .is_some_and(|metadata| metadata.is_file && metadata.size <= 8 * 1024 * 1024)
                && let Ok(Some(digest)) = fs.checksum_file(&path, false, Some(&sandbox)).await
                && digest.file_bytes <= 8 * 1024 * 1024
                && digest.sha256 == prior.mismatch.current_content_sha256
            {
                reused_failure = Some(prior);
            }
            let failure_was_reused = reused_failure.is_some();
            let repeated_note = reused_failure.as_ref().map(|prior| format!(
                "\nReused confirmed no-effect preflight failure from call {}: patch semantics, source revision and engine context match. Use the retained Retry Patch receipt for intentional re-verification.",
                prior.call_id,
            )).unwrap_or_default();
            let verified = match reused_failure {
                Some(prior) => Err(
                    codex_apply_patch::ApplyPatchError::PatchContextMismatch(prior.mismatch)),
                None => codex_apply_patch::verify_apply_patch_args(
                    args, turn_environment.cwd(), fs.as_ref(), Some(&sandbox),
                ).await,
            };
            match verified {
                Ok(changes) => {
                    let (changes, reconciliation) = super::source_path_repair::prepare(
                        changes, &refusal_ctx, turn_environment, &cancellation_token, checkout, untracked,
                    ).await;
                    refuse_test_creation(&changes, fs.as_ref(), &sandbox).await?;
                    let (file_paths, effective_additional_permissions, file_system_sandbox_policy) =
                        effective_patch_permissions(
                            session.as_ref(),
                            turn.as_ref(),
                            turn_environment.environment.approval_scope_id(),
                            &changes,
                            turn_environment.cwd(),
                        )
                        .await
                        .map_err(|error| {
                            FunctionCallError::RespondToModel(format!(
                                "apply_patch cannot enforce filesystem permissions for the selected environment: {error}"
                            ))
                        })?;
                    let apply =
                        apply_patch::assess_apply_patch(&turn, &file_system_sandbox_policy, changes)?;
                    let changes = convert_apply_patch_to_protocol(&apply.action);
                    let emitter = ToolEmitter::apply_patch_for_environment(
                        changes.clone(),
                        apply.auto_approved,
                        turn_environment.environment_id.clone(),
                    ).with_captured_environment(turn_environment);
                    let req = ApplyPatchRequest {
                        native_checkpoint: checkpoint,
                        workspace_lease: Arc::new(workspace_operation_permit),
                        cancellation_token,
                        turn_environment: turn_environment.clone(),
                        action: apply.action,
                        file_paths,
                        changes,
                        exec_approval_requirement: apply.exec_approval_requirement,
                        permissions_preapproved: effective_additional_permissions
                            .permissions_preapproved,
                    };
                    run_owned_patch(req, refusal_ctx, Some(tracker), emitter, reconciliation).await
                }
                Err(parse_error) => {
                    if !failure_was_reused
                        && matches!(&parse_error, codex_apply_patch::ApplyPatchError::PatchContextMismatch(_))
                    {
                        let key = failure_key.or_else(|| codex_apply_patch::parse_patch(&retained_input).ok()
                            .and_then(|args| apply_patch_retries::failure_key(&args, &failure_context())));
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
                    let mismatches: &[codex_apply_patch::PatchContextMismatch] = match parse_error.primary_error() {
                        codex_apply_patch::ApplyPatchError::PatchContextMismatch(mismatch) => {
                            std::slice::from_ref(mismatch)
                        }
                        codex_apply_patch::ApplyPatchError::MultiplePatchConflicts { mismatches, .. } => {
                            mismatches
                        }
                        _ => &[],
                    };
                    let mismatch = mismatches.first();
                    let observed_source = mismatch.map(|first| serde_json::json!({
                        "path": first.canonical_path, "sha256": first.current_content_sha256,
                        "hunk": first.hunk_ordinal, "chunk": first.chunk_ordinal,
                        "conflicts_omitted": mismatches.len().saturating_sub(16),
                        "conflicts": mismatches.iter().take(16).map(|mismatch| serde_json::json!({
                            "path": mismatch.canonical_path, "sha256": mismatch.current_content_sha256,
                            "hunk": mismatch.hunk_ordinal, "chunk": mismatch.chunk_ordinal,
                            "kind": mismatch.kind,
                        })).collect::<Vec<_>>(),
                    }));
                    // A receipt replays the submitted revision guards, so only a
                    // fresh reconciled patch can recover from a stale guard.
                    let guard_mismatch = parse_error.is_revision_guard_mismatch();
                    let retry = (!guard_mismatch
                        && !requested_hunks.iter().any(codex_apply_patch::Hunk::has_exact_anchor)).then(|| {
                        session.services.retained_patches.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retain(&retained_input, &turn_environment.environment_id,
                                &turn_environment.owner_id(),
                                turn_environment.cwd(), &Default::default(), observed_source)
                    }).flatten();

                    let read_note =
                        read_snapshot_note(&session, turn_environment, mismatches).await;
                    let rejected = codex_apply_patch::AppliedPatchDelta::rejected(
                        &requested_hunks, turn_environment.cwd(), &parse_error,
                    );
                    Ok(ApplyPatchToolOutput::from_delta(
                        format!("apply_patch verification failed: {parse_error}{read_note}{repeated_note}"), false,
                        &rejected, call_id.clone(), Some(turn_environment.environment_id.clone()),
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
        match result {
            Err(FunctionCallError::Structured(failure)) if !cancellation.is_cancelled() => {
                Ok(ApplyPatchToolOutput::from_delta(
                    failure.message.clone(), false, &unattempted, call_id, response_environment_id,
                ).with_failure(*failure))
            }
            Err(FunctionCallError::RespondToModel(text)) if !cancellation.is_cancelled() => {
                Ok(ApplyPatchToolOutput::from_delta(
                    text, false, &unattempted, call_id, response_environment_id,
                ))
            }
            result => result,
        }
    }
}

impl CoreToolRuntime for ApplyPatchHandler {
    fn cancellation_recovery(
        &self,
        result: Option<&serde_json::Value>,
        error: Option<&str>,
    ) -> crate::tools::context::ToolEffectRecovery {
        match result.filter(|value| value["changes_exact"] == true && value["changes"].is_array()) {
            Some(result) => crate::tools::context::ToolEffectRecovery::committed(result.clone()),
            None => crate::tools::context::ToolEffectRecovery::unknown(result, error),
        }
    }

    fn native_addition_paths(&self, payload: &ToolPayload) -> Option<Vec<PathBuf>> {
        // Some(empty) identifies a mutator with no safe narrow footprint;
        // it must not be mistaken for a non-workspace parallel tool.
        Some(
            (|| {
                let ToolPayload::Custom { input } = payload else {
                    return None;
                };
                let (_, patch) = apply_patch_operations::split(input).ok()?;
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
        let (operation_id, patch) = apply_patch_operations::split(&command).ok()?;
        if apply_patch_retries::is_retry(&patch)
            && let Ok(retry) = prepare_retained_retry(
                &invocation
                    .session
                    .services
                    .retained_patches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                &patch,
            )
        {
            command = apply_patch_operations::with_id(&retry.args.patch, operation_id.as_deref()).ok()?;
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
        let (operation_id, original_patch) = apply_patch_operations::split(&original)?;
        let command = apply_patch_operations::with_id(updated, operation_id.as_deref())?;
        let (_, patch) = apply_patch_operations::split(&command)?;
        if apply_patch_retries::is_retry(&original_patch)
        {
            let updated_guards = {
                let args = codex_apply_patch::parse_patch(&patch)
                    .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?;
                validate_retained_retry_hunks(&args.hunks)
                    .map_err(FunctionCallError::RespondToModel)?;
                args.revision_guards
            };
            let mut retained = invocation
                .session
                .services
                .retained_patches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let retry = prepare_retained_retry(&retained, &original_patch)
                .map_err(FunctionCallError::RespondToModel)?;
            // Hooks can add or reorder preconditions, but not remove any of
            // the path/revision pairs carried by the retained retry.
            fn guard_key(guard: &codex_apply_patch::FileRevisionGuard) -> (&Path, Option<&str>) {
                (guard.path.as_path(), guard.expected_sha256.as_ref().map(codex_apply_patch::SourceHashRef::as_str))
            }
            let updated_guard_keys = updated_guards.iter().map(guard_key).collect::<BTreeSet<_>>();
            if !retry
                .args
                .revision_guards
                .iter()
                .all(|guard| updated_guard_keys.contains(&guard_key(guard)))
            {
                return Err(FunctionCallError::RespondToModel(
                    "retained retry hook must preserve the original revision guards; submit a fresh reconciled patch to change them".into(),
                ));
            }
            let environment = resolve_tool_environment(
                &invocation.step_context.environments,
            )?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel("retained patch environment is not ready".into())
            })?;
            if environment.environment_id != retry.environment_id
                || environment.cwd() != &retry.cwd
                || environment.owner_id() != retry.environment_instance
            {
                return Err(FunctionCallError::RespondToModel(
                    "retained patch environment owner or working directory changed".into(),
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
                input: apply_patch_operations::with_id(&format!("*** Begin Patch\n*** Retry Patch: {id}\n*** End Patch"), operation_id.as_deref())?,
            };
            drop(retained);
            return Ok(invocation);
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

fn patch_admission_refused(message: String, kind: &str) -> FunctionCallError {
    let mut failure = ToolFailure::handler_refusal(ToolFailureCode::Failed, message, kind);
    failure.safe_next_actions = vec![
        "Resolve the reported admission issue through the owning checkout and native guarded workflow before submitting a patch.".into(),
    ];
    FunctionCallError::structured(failure)
}

const PATCH_WORKSPACE_CANCELLED: &str = "apply_patch cancelled while waiting for the workspace";

fn patch_workspace_cancelled() -> ToolFailure {
    let mut failure = ToolFailure::no_effects(ToolFailureCode::Cancelled, PATCH_WORKSPACE_CANCELLED);
    failure.safe_next_actions = vec![
        "Respect the cancellation; do not reissue the patch automatically.".into(),
    ];
    failure
}

enum PatchWorkspaceWaitError {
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

async fn acquire_patch_workspace(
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

fn native_addition_paths(hunks: &[Hunk]) -> Option<Vec<PathBuf>> {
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
async fn run_owned_patch(
    req: ApplyPatchRequest,
    tool_ctx: ToolCtx,
    tracker: Option<SharedTurnDiffTracker>,
    emitter: ToolEmitter,
    mut reconciliation: super::source_path_repair::Reconciliation,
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
                tracing::debug!(%error, "managed-patch evidence not registered; applying untracked");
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
                tracing::warn!(%evidence_error, "no-effect managed-patch evidence could not be settled");
            }
            return Err(FunctionCallError::Fatal(error.to_string()));
        }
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
        let event_ctx = ToolEventCtx::new(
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
            match super::workspace::record(home, &owner, parent, &tool_ctx.turn.sub_id, runtime.committed_delta()).await {
                Ok(bridges) => if let Some(tracker) = &tracker {
                    tracker.lock().await.workspace_bridges = bridges;
                },
                Err(error) => tracing::warn!(%error, "workspace journal unavailable; no ownership inferred"),
            }
        }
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
                Ok(output)
            }
            Err(FunctionCallError::RespondToModel(text)) => {
                let exact_anchor = parsed.as_ref().is_none_or(|args|
                    args.hunks.iter().any(codex_apply_patch::Hunk::has_exact_anchor));
                // A receipt replays its revision guards, so a stale guard
                // needs a fresh reconciled patch instead.
                let retry = (!runtime.revision_guard_mismatch()
                    && !exact_anchor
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
                            && let Some(activity) = super::workspace::read_activity(home,path.as_path(),&owner).await {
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

