use std::collections::BTreeSet;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::FunctionCallError;
use crate::apply_patch;
use crate::apply_patch::InternalApplyPatchInvocation;
use crate::apply_patch::convert_apply_patch_to_protocol;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::command_execution::CommandExecutionLedger;
use crate::tools::command_execution::InputStateDetermined;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::ApplyPatchToolOutput;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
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
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::require_implementation_mode;
use crate::tools::runtimes::apply_patch::ApplyPatchRequest;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntimeOutput;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_apply_patch::ParseError;
use codex_apply_patch::StreamingPatchParser;
use codex_exec_server::ExecutorFileSystem;
use codex_features::Feature;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::FileChange;
use codex_protocol::protocol::PatchApplyUpdatedEvent;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

const APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct ApplyPatchInterceptionError {
    error: FunctionCallError,
    proof: Option<InputStateDetermined>,
}

impl ApplyPatchInterceptionError {
    fn correctness(error: codex_apply_patch::ApplyPatchError) -> Self {
        let proof = match &error {
            codex_apply_patch::ApplyPatchError::ImplicitInvocation => {
                Some(InputStateDetermined::ApplyPatchImplicitInvocation)
            }
            codex_apply_patch::ApplyPatchError::EnvironmentIdMismatch { .. } => {
                Some(InputStateDetermined::ApplyPatchEnvironmentIdMismatch)
            }
            _ => None,
        };
        let mut failure = crate::tools::runtimes::apply_patch::patch_failure(&error);
        mark_intercepted_patch_refusal(&mut failure);
        Self {
            error: FunctionCallError::structured(failure),
            proof,
        }
    }

    pub(crate) async fn record_attempt_failure(
        &self,
        ledger: &CommandExecutionLedger,
        key: &CommandAttemptKey,
    ) {
        if let Some(proof) = self.proof {
            ledger
                .record_input_state_determined_failure(
                    key,
                    proof,
                    RawOutputArtifact::unavailable(proof.evidence_description()),
                    -1,
                )
                .await;
        } else {
            ledger.record_exit(key, -1).await;
        }
    }

    pub(crate) fn into_error(self) -> FunctionCallError {
        self.error
    }
}

impl From<FunctionCallError> for ApplyPatchInterceptionError {
    fn from(error: FunctionCallError) -> Self {
        Self { error, proof: None }
    }
}

/// Handles freeform `apply_patch` requests and routes verified patches to the
/// selected environment filesystem.
#[derive(Default)]
pub struct ApplyPatchHandler {
    multi_environment: bool,
}

impl ApplyPatchHandler {
    pub(crate) fn new(multi_environment: bool) -> Self {
        Self { multi_environment }
    }
}

#[derive(Default)]
struct ApplyPatchArgumentDiffConsumer {
    parser: StreamingPatchParser,
    input: String,
    prefix_scanned: usize,
    prefix_line_start: usize,
    prefix_has_begin: bool,
    envelope_kind: Option<bool>,
    parse_error: Option<ParseError>,
    last_sent_at: Option<Instant>,
    pending: Option<String>,
}

impl ToolArgumentDiffConsumer for ApplyPatchArgumentDiffConsumer {
    fn consume_diff(
        &mut self,
        turn: &TurnContext,
        call_id: String,
        diff: &str,
    ) -> Option<EventMsg> {
        if !turn
            .config
            .features
            .enabled(Feature::ApplyPatchStreamingEvents)
        {
            return None;
        }

        self.push_delta(call_id, diff)
            .map(EventMsg::PatchApplyUpdated)
    }

    fn finish(&mut self) -> Result<Option<EventMsg>, FunctionCallError> {
        self.finish_update_on_complete()
            .map(|event| event.map(EventMsg::PatchApplyUpdated))
    }
}

impl ApplyPatchArgumentDiffConsumer {
    fn push_delta(&mut self, call_id: String, delta: &str) -> Option<PatchApplyUpdatedEvent> {
        if self.parse_error.is_some() {
            return None;
        }
        let delta = match self.envelope_kind {
            Some(false) => delta,
            Some(true) => {
                self.input.push_str(delta);
                return None;
            }
            None => {
                self.input.push_str(delta);
                // Inspect complete leading lines once; body lines (including
                // diff content containing marker strings) belong to the parser.
                for (relative, _) in self.input[self.prefix_scanned..].match_indices('\n') {
                    let end = self.prefix_scanned + relative;
                    let line = self.input[self.prefix_line_start..end].trim_end_matches('\r');
                    self.prefix_line_start = end + 1;
                    if !self.prefix_has_begin {
                        let line = line.trim_start();
                        if line.is_empty() {
                            continue;
                        }
                        self.prefix_has_begin = line == "*** Begin Patch";
                        if self.prefix_has_begin {
                            continue;
                        }
                        self.envelope_kind = Some(line.starts_with("*** Retry Patch: "));
                    } else {
                        self.envelope_kind = Some(
                            line.starts_with("*** Operation ID: ")
                                || line.starts_with("*** Evidence Review:")
                                || line.starts_with("*** Retry Patch: "),
                        );
                    }
                    break;
                }
                self.prefix_scanned = self.input.len();
                if self.envelope_kind != Some(false) {
                    return None;
                }
                &self.input
            }
        };
        let includes_newline = delta.contains('\n');
        let parsed = self.parser.push_delta_in_place(delta);
        self.input = String::new();
        match parsed {
            Ok(()) => {}
            Err(err) => {
                self.parse_error = Some(err);
                self.pending = None;
                return None;
            }
        }
        if self.parser.hunks().is_empty() {
            return None;
        }
        // A fragment without a newline is buffered by the parser and cannot
        // change the preview. Only use it to flush an already pending update.
        if self.pending.is_none() && !includes_newline {
            return None;
        }

        let now = Instant::now();
        match self.last_sent_at {
            Some(last_sent_at)
                if now.duration_since(last_sent_at) < APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL =>
            {
                self.pending = Some(call_id);
                None
            }
            Some(_) | None => {
                self.pending = None;
                self.last_sent_at = Some(now);
                Some(PatchApplyUpdatedEvent {
                    call_id,
                    changes: convert_apply_patch_hunks_to_protocol(self.parser.hunks()),
                })
            }
        }
    }

    fn finish_update_on_complete(
        &mut self,
    ) -> Result<Option<PatchApplyUpdatedEvent>, FunctionCallError> {
        let (operation, patch) = apply_patch_operations::split(&self.input)?;
        if operation.is_some() || apply_patch_operations::evidence_review(&self.input).is_some() {
            if !apply_patch_retries::is_retry(&patch) {
                codex_apply_patch::parse_patch(&patch).map_err(|e| FunctionCallError::RespondToModel(e.to_string()))?;
            }
            return Ok(None);
        }
        if apply_patch_retries::is_retry(&self.input) {
            apply_patch_retries::validate_retry(&self.input)
                .map_err(FunctionCallError::RespondToModel)?;
            return Ok(None);
        }
        if let Some(err) = &self.parse_error {
            return Err(FunctionCallError::structured(crate::tools::runtimes::apply_patch::patch_failure(
                &codex_apply_patch::ApplyPatchError::ParseError(err.clone()),
            )));
        }

        let end = if self.envelope_kind.is_none() {
            self.parser.push_delta_in_place(&self.input)
        } else {
            Ok(())
        };
        if let Err(err) = end.and_then(|()| self.parser.finish_in_place()) {
            self.pending = None;
            let response = FunctionCallError::structured(crate::tools::runtimes::apply_patch::patch_failure(
                &codex_apply_patch::ApplyPatchError::ParseError(err.clone()),
            ));
            self.parse_error = Some(err);
            return Err(response);
        }

        let event = self.pending.take().map(|call_id| PatchApplyUpdatedEvent {
            call_id,
            changes: convert_apply_patch_hunks_to_protocol(self.parser.hunks()),
        });
        if event.is_some() {
            self.last_sent_at = Some(Instant::now());
        }
        Ok(event)
    }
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
                additional_permissions: None,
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
        create_apply_patch_freeform_tool(self.multi_environment)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, mut invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Custom { input } = &invocation.payload else {
                return self.handle_call(invocation, &mut false).await.map(boxed_tool_output);
            };
            let original = input.clone();
            let review = apply_patch_operations::evidence_review(input).map(str::to_owned);
            let (declared_id, patch) = apply_patch_operations::split(input)?;
            let operation_id = declared_id.unwrap_or_else(|| invocation.call_id.clone());
            let binding =
                apply_patch_operations::binding(original, &invocation.step_context.environments);
            let home = invocation.step_context.turn.config.codex_home.clone();
            let thread = invocation.session.thread_id.to_string();
            let id = operation_id.clone();
            let terminal_tasks = invocation.session.terminal_tasks.clone();
            // CLAUDE-AT14/AT15: only a typed bound writer can publish a settled-change advisory, so any
            // other apply_patch keeps the unchanged path (no receipt copy, no extra work).
            let settled_push = invocation
                .session
                .services
                .agent_control
                .task_coordinator()
                .binding_for_turn(&invocation.step_context.turn)
                .map(|_| (invocation.session.clone(), invocation.step_context.turn.clone()));
            let handler = Self::new(self.multi_environment);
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
                // Capture before dispatch, never while holding a workspace/mutation gate.
                // Missing or invalid self-reports affect diagnostics only.
                let review = super::evidence_memory::before_patch(&invocation, review.as_deref()).await;
                let mut cancelled_waiting_for_workspace = false;
                let result = match handler.handle_call(invocation, &mut cancelled_waiting_for_workspace).await {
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
                        output.diagnostics.insert(0, review);
                        Some(output.structured_result())
                    }
                    Err(_) if cancelled_waiting_for_workspace => {
                        // No workspace permit was acquired, so no file mutation
                        // was possible. Preserve the live cancellation result.
                        let mut no_effect = ApplyPatchToolOutput::from_delta(
                            PATCH_WORKSPACE_CANCELLED.to_string(),
                            false,
                            &Default::default(),
                            operation_id,
                            None,
                        ).with_failure(codex_protocol::tool_failure::ToolFailure::new(
                            codex_protocol::tool_failure::ToolFailureCode::Cancelled,
                            PATCH_WORKSPACE_CANCELLED,
                        ));
                        no_effect.diagnostics.insert(0, review);
                        Some(no_effect.structured_result())
                    }
                    Err(_) => None,
                };
                let settled_receipt = settled_push.as_ref().and_then(|_| receipt.clone());
                if let Some(receipt) = receipt {
                    tokio::task::spawn_blocking(move || operation.finish(&receipt)).await
                        .map_err(|e| FunctionCallError::Fatal(format!("Patch receipt owner failed: {e}")))??;
                }
                if let (Some((session, turn)), Some(settled)) = (settled_push, settled_receipt) {
                    publish_settled_change(&session, &turn, &settled).await;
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
            let selected_environment_id =
                require_environment_id(args.environment_id.as_deref(), self.multi_environment)?;

            // Verify the parsed patch against the selected environment filesystem.
            let turn_environment = crate::tools::handlers::wait_for_observed_tool_environment(
                &step_context.environments,
                selected_environment_id.as_deref(),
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
                ApplyPatchRuntime::assignment_refusal(&refusal_ctx, turn_environment).await
            {
                return Err(FunctionCallError::structured(refusal));
            }
            tracker.lock().await.observe_environment_scope(&step_context.environments, turn_environment);
            if retry_scope.as_ref().is_some_and(|(id, instance, cwd)| {
                id != &turn_environment.environment_id
                    || instance != &turn_environment.owner_id()
                    || cwd != turn_environment.cwd()
            }) {
                return Err(FunctionCallError::RespondToModel(
                    "retained patch belongs to a different execution environment or working directory".into(),
                ));
            }
            let fs = turn_environment.environment.get_filesystem();
            let sandbox = turn.file_system_sandbox_context(
                /*additional_permissions*/ None,
                turn_environment.cwd(),
            );
            let workspace_operation_permit = match acquire_patch_workspace(
                turn_environment,
                turn_environment.cwd(),
                native_addition_paths(&args.hunks).as_deref(),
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
            {
                if digest.sha256 == prior.mismatch.current_content_sha256 {
                    reused_failure = Some(prior);
                }
            }
            let failure_was_reused = reused_failure.is_some();
            let repeated_note = reused_failure.as_ref().map(|prior| format!(
                "\nReused confirmed no-effect preflight failure from call {}: patch semantics, source revision and engine context match. Use the retained Retry Patch receipt for intentional re-verification.",
                prior.call_id,
            )).unwrap_or_default();
            let verified = match reused_failure {
                Some(prior) => codex_apply_patch::MaybeApplyPatchVerified::CorrectnessError(
                    codex_apply_patch::ApplyPatchError::PatchContextMismatch(prior.mismatch)),
                None => codex_apply_patch::verify_apply_patch_args(
                    args, turn_environment.cwd(), fs.as_ref(), Some(&sandbox),
                ).await,
            };
            match verified {
                codex_apply_patch::MaybeApplyPatchVerified::Body(changes) => {
                    let (changes, repair_note) = super::source_path_repair::prepare(
                        changes, &refusal_ctx, turn_environment, &cancellation_token,
                    ).await;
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
                    let invocation =
                        apply_patch::apply_patch(turn.as_ref(), &file_system_sandbox_policy, changes)
                            .await;
                    match invocation {
                        InternalApplyPatchInvocation::Output(item) => {
                            let content = item?;
                            Ok(ApplyPatchToolOutput::from_text(content, call_id.clone()))
                        }
                        InternalApplyPatchInvocation::DelegateToRuntime(apply) => {
                            let changes = convert_apply_patch_to_protocol(&apply.action);
                            let emitter = ToolEmitter::apply_patch_for_environment(
                                changes.clone(),
                                apply.auto_approved,
                                turn_environment.environment_id.clone(),
                            ).with_captured_environment(turn_environment);
                            let req = ApplyPatchRequest {
                                cancellation_token,
                                turn_environment: turn_environment.clone(),
                                action: apply.action,
                                file_paths,
                                changes,
                                exec_approval_requirement: apply.exec_approval_requirement,
                                permissions_preapproved: effective_additional_permissions
                                    .permissions_preapproved,
                            };

                            let tool_ctx = ToolCtx {
                                session: session.clone(),
                                turn: turn.clone(),
                                call_id: call_id.clone(),
                                tool_name: tool_name.clone(),
                            };
                            let mut output = run_owned_patch(
                                req,
                                tool_ctx,
                                Some(tracker),
                                emitter,
                                workspace_operation_permit,
                            )
                            .await?;
                            append_path_repair_note(&mut output, repair_note.as_deref());
                            Ok(output)
                        }
                    }
                }
                codex_apply_patch::MaybeApplyPatchVerified::CorrectnessError(parse_error) => {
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
                codex_apply_patch::MaybeApplyPatchVerified::ShellParseError(error) => {
                    tracing::trace!("Failed to parse apply_patch input, {error:?}");
                    Err(FunctionCallError::RespondToModel(format!(
                        "apply_patch received invalid patch input: {error:?}"
                    )))
                }
                codex_apply_patch::MaybeApplyPatchVerified::NotApplyPatch => {
                    Err(FunctionCallError::RespondToModel(
                        "apply_patch expects a patch beginning with *** Begin Patch and ending with *** End Patch".to_string(),
                    ))
                }
            }
        }
        .await;
        let outcome = if cancellation.is_cancelled() {
            "cancelled"
        } else if result
            .as_ref()
            .is_ok_and(|output| output.success_for_logging())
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
                if args.environment_id.is_some() {
                    return None;
                }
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

    fn create_diff_consumer(&self) -> Option<Box<dyn ToolArgumentDiffConsumer>> {
        Some(Box::<ApplyPatchArgumentDiffConsumer>::default())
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
                Some(&retry.environment_id),
            )?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel("retained patch environment is not ready".into())
            })?;
            if environment.cwd() != &retry.cwd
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

const PATCH_WORKSPACE_CANCELLED: &str = "apply_patch cancelled while waiting for the workspace";

enum PatchWorkspaceWaitError {
    Cancelled,
    Admission(String),
}

impl From<PatchWorkspaceWaitError> for FunctionCallError {
    fn from(error: PatchWorkspaceWaitError) -> Self {
        Self::RespondToModel(match error {
            PatchWorkspaceWaitError::Cancelled => PATCH_WORKSPACE_CANCELLED.to_string(),
            PatchWorkspaceWaitError::Admission(error) => error,
        })
    }
}

/// CLAUDE-AT14/AT15: after an exact, successful receipt settles, notify
/// active typed siblings in the same checkout about the paths they read.
/// This is best effort and does not load or start a recipient turn.
async fn publish_settled_change(session: &Session, turn: &TurnContext, receipt: &serde_json::Value) {
    use crate::agent_communication::{AgentCommunicationContext, AgentCommunicationKind};
    use codex_agent_task_store::AssignmentAdmissionOrigin;
    use codex_agent_task_store::normalize_absolute_source_path;
    use codex_protocol::AgentPath;
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::InterAgentCommunication;

    if receipt["success"].as_bool() != Some(true)
        || receipt["outcome"].as_str() != Some("committed")
        || receipt["changes_exact"].as_bool() != Some(true)
    {
        return;
    }
    let (Some(changes), Some(operation_id)) =
        (receipt["changes"].as_array(), receipt["operation_id"].as_str())
    else {
        return;
    };
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let writer_thread = session.thread_id.to_string();
    let Some(writer) = coordinator.binding_for_turn(turn)
        .filter(|binding| binding.thread_id.as_deref() == Some(writer_thread.as_str()))
    else {
        return;
    };
    let Some(author) = turn.session_source.get_agent_path()
        .filter(|path| !path.is_root() && path.as_str() == writer.agent_path)
    else {
        return;
    };
    let Some((parent_path, _)) = author.as_str().rsplit_once('/') else {
        return;
    };
    let Ok(writer_task) = coordinator.get_agent_task_authorization(writer.assignment_id).await
    else {
        return;
    };
    if writer_task.admission_origin != AssignmentAdmissionOrigin::Typed
        || writer_task.current_attempt.attempt_id != writer.attempt_id
        || writer_task.assignment.repository_id.is_empty()
        || writer_task.assignment.workspace_id.is_empty()
    {
        return;
    }

    // Changes are in application order. Retain the final written digest for
    // each endpoint, not an intermediate write or a move's vanished source.
    let root = Path::new(&writer_task.repo_root);
    let relative = |path: &str| normalize_absolute_source_path(root, Path::new(path)).ok();
    let mut writes = indexmap::IndexMap::new();
    for change in changes {
        let Some(path) = change["path"].as_str() else {
            continue;
        };
        let source = relative(path);
        if change["kind"].as_str() == Some("delete") || change["move_path"].is_string() {
            if let Some(source) = source.as_ref() {
                writes.shift_remove(source);
            }
        }
        let Some(sha) = change["write_receipt"]["sha256"].as_str() else {
            continue;
        };
        let destination = match change["move_path"].as_str() {
            Some(path) => relative(path),
            None => source,
        };
        if let Some(path) = destination
            && writer_task.assignment.write_scope.iter().any(|scope| scope.covers_path(&path))
        {
            writes.shift_remove(&path);
            writes.insert(path, sha);
        }
    }
    if writes.is_empty() {
        return;
    }

    let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
        return;
    };
    let Ok(bindings) = store.list_agent_task_bindings(root, None).await else {
        return;
    };
    for binding in bindings {
        let Some(thread) = binding.thread_id.as_deref() else {
            continue;
        };
        if thread == writer_thread
            || !binding.agent_path.rsplit_once('/').is_some_and(|(parent, _)| parent == parent_path)
        {
            continue;
        }
        let Ok(task) = coordinator.get_agent_task_authorization(binding.assignment_id).await else {
            continue;
        };
        if task.admission_origin != AssignmentAdmissionOrigin::Typed
            || task.current_attempt.attempt_id != binding.attempt_id
            || task.current_attempt.state.is_terminal()
            || task.assignment.repository_id != writer_task.assignment.repository_id
            || task.assignment.workspace_id != writer_task.assignment.workspace_id
        {
            continue;
        }
        // Build the list without a nested-reference filter closure in the
        // Send future, and drop the map iterator before awaiting delivery.
        let mut relevant = Vec::new();
        for (path, sha) in &writes {
            if task
                .assignment
                .read_scope
                .iter()
                .any(|scope| scope.covers_path(path))
            {
                relevant.push((path, *sha));
            }
        }
        if relevant.is_empty() {
            continue;
        }
        let (Ok(thread_id), Ok(recipient)) =
            (ThreadId::from_string(thread), binding.agent_path.parse::<AgentPath>())
        else {
            continue;
        };
        if control.ensure_agent_in_tree(thread_id).await.is_err() {
            continue;
        }
        for (path, sha) in relevant {
            let text = serde_json::json!({
                "kind": "kdr_at14_settled_source_change",
                "source_path": path,
                "new_sha256": sha,
                "operation_id": operation_id,
                "writer_assignment": writer.assignment_id,
                "writer_attempt": writer.attempt_id,
                "workspace": writer_task.assignment.workspace_id,
                "advisory": "A sibling's apply_patch settled this exact change; a copy you already read is stale. Re-read before relying on it. Not a lock, instruction or scope grant.",
            })
            .to_string();
            let communication = InterAgentCommunication::new(
                author.clone(), recipient.clone(), Vec::new(), text, /*trigger_turn*/ false,
            );
            if let Err(error) = control
                .send_inter_agent_communication(
                    thread_id,
                    communication,
                    AgentCommunicationContext::new(
                        AgentCommunicationKind::SettledSourceAdvisory,
                        session.thread_id,
                    ),
                )
                .await
            {
                tracing::warn!("settled-change push to {thread} was not queued: {error}");
            }
        }
    }
}

async fn acquire_patch_workspace(
    environment: &TurnEnvironment,
    cwd: &PathUri,
    additions: Option<&[PathBuf]>,
    cancellation_token: &tokio_util::sync::CancellationToken,
    turn_timing_state: &Arc<crate::turn_timing::TurnTimingState>,
    holder: crate::scoped_workspace_gate::WorkspaceGateCall,
) -> Result<Option<crate::scoped_workspace_gate::WorkspaceLease>, PatchWorkspaceWaitError> {
    // Waiting for another patch is tool activity, not model orchestration or
    // executor setup. Validation has a separate gate.
    let _tool_wait = turn_timing_state.begin_tool_execution();
    let _phase = crate::tools::tool_dispatch_trace::begin_tool_phase("patch_gate_wait");
    // The admitted lease names this call, so a patch that times out behind it
    // in any session of this process can attribute its wait.
    let acquisition = crate::scoped_workspace_gate::WORKSPACE_GATE_CALL.scope(
        holder,
        crate::workspace_operation_gate::acquire_patch_additions_with_timeout(
            &environment.environment,
            cwd,
            additions,
        ),
    );
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => Err(PatchWorkspaceWaitError::Cancelled),
        permit = acquisition => permit.map(Some).map_err(PatchWorkspaceWaitError::Admission),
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

// An admitted patch owns its filesystem operations, mutation evidence and diff
// publication until they settle, even if the dispatch waiter is force-aborted.
async fn run_owned_patch(
    req: ApplyPatchRequest,
    tool_ctx: ToolCtx,
    tracker: Option<SharedTurnDiffTracker>,
    emitter: ToolEmitter,
    workspace_operation_permit: Option<crate::scoped_workspace_gate::WorkspaceLease>,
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
        emitter
            .begin(event_ctx)
            .await
            .map_err(|error| FunctionCallError::Fatal(error.to_string()))?;
        let mut orchestrator = ToolOrchestrator::new();
        let mut runtime =
            ApplyPatchRuntime::with_workspace_operation_permit(workspace_operation_permit);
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
        let (out, delta) = match out {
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
        let result = emitter.finish(event_ctx, out, delta.as_ref()).await;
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
        let result = match result {
            Ok(text) => Ok(ApplyPatchToolOutput::from_delta(
                text,
                true,
                receipt_delta,
                tool_ctx.call_id.clone(),
                Some(req.turn_environment.environment_id.clone()),
            )),
            Err(FunctionCallError::RespondToModel(text)) => {
                let exact_anchor = parsed.as_ref().is_none_or(|args|
                    args.hunks.iter().any(codex_apply_patch::Hunk::has_exact_anchor));
                // Shell interception can verify relative paths after `cd`.
                // The dedicated tool cannot select that working directory, so
                // never offer a receipt that would replay those paths elsewhere.
                // A receipt also replays the submitted revision guards, so a
                // stale guard needs a fresh reconciled patch instead.
                let retry = (req.action.cwd == *req.turn_environment.cwd()
                    && !runtime.revision_guard_mismatch()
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
        };
        let reversal_candidates = historical_reversal_candidates(receipt_delta);
        let regression_changes = super::evidence_memory::patch_changes(receipt_delta);
        // Release the workspace gate before optional history reads. Advisories
        // must neither hold mutation locks nor change execution/approval results.
        drop(runtime);
        let mut result = result;
        if let Ok(output) = &mut result {
            output.diagnostics.extend(super::evidence_memory::changed_behavior(
                &req, tool_ctx.turn.as_ref(), regression_changes,
            ).await);
        }
        if let Ok(output) = &mut result
            && !reversal_candidates.is_empty()
        {
            output.diagnostics.extend(patch_reversal_warnings(
                &req, tool_ctx.turn.as_ref(), reversal_candidates,
            ).await);
        }
        result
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

fn historical_reversal_candidates(
    delta: &codex_apply_patch::AppliedPatchDelta,
) -> Vec<codex_git_utils::ReversalCandidate> {
    use codex_apply_patch::AppliedPatchFileChange;
    let mut net = std::collections::BTreeMap::new();
    let mut bytes = 0usize;
    for change in delta.changes() {
        let (old, new) = match &change.change {
            AppliedPatchFileChange::Add { content, overwritten_content } => (
                overwritten_content.as_deref().unwrap_or(""), content.as_str(),
            ),
            AppliedPatchFileChange::Update { old_content, new_content, .. } => (
                old_content.as_str(), new_content.as_str(),
            ),
            AppliedPatchFileChange::Delete { content } => (content.as_str(), ""),
        };
        bytes = bytes.saturating_add(old.len()).saturating_add(new.len());
        if bytes > 256 * 1024 || net.len() > 8 {
            // Check before endpoint_change clones any source buffers. On a
            // partial input, do not blame an intermediate edit later undone.
            return vec![codex_git_utils::ReversalCandidate {
                path: PathBuf::new(), lines: Vec::new(), text: None,
            }];
        }
        let endpoint = delta.endpoint_change(change);
        let baseline = net.remove(&endpoint.path).map(|(before, _)| before);
        if matches!(&change.change, AppliedPatchFileChange::Delete { .. }) {
            continue;
        }
        let path = match endpoint.change {
            AppliedPatchFileChange::Update { move_path: Some(path), .. } => path,
            _ => endpoint.path,
        };
        net.entry(path).and_modify(|(_, after)| *after = new)
            .or_insert((baseline.unwrap_or(old), new));
    }
    if net.len() > 8 {
        return vec![codex_git_utils::ReversalCandidate { path: PathBuf::new(), lines: Vec::new(), text: None }];
    }
    let mut candidates = Vec::new();
    for (path, (old, new)) in net {
        let previous = old.lines().map(str::trim).collect::<BTreeSet<_>>();
        let lines = new.lines().enumerate().filter_map(|(index, text)| {
            let text = text.trim();
            (!previous.contains(text) && text.chars().any(char::is_alphanumeric))
                .then(|| (index + 1, text.to_owned()))
        }).collect::<Vec<_>>();
        let text = (!old.is_empty() && !new.is_empty() && old != new
            && old.lines().take(513).count() <= 512 && new.lines().take(513).count() <= 512)
            .then(|| (old.to_owned(), new.to_owned()));
        if !lines.is_empty() {
            candidates.push(codex_git_utils::ReversalCandidate { path, lines, text });
        }
    }
    candidates
}

async fn patch_reversal_warnings(
    req: &ApplyPatchRequest,
    turn: &TurnContext,
    candidates: Vec<codex_git_utils::ReversalCandidate>,
) -> Vec<serde_json::Value> {
    let skipped = |reason: &str| vec![serde_json::json!({
        "kind": "historical_reversal_check_skipped", "advisory_only": true, "reason": reason,
    })];
    if req.turn_environment.environment.is_remote()
        || !turn.file_system_sandbox_policy().has_full_disk_read_access()
    {
        return skipped("requires_local_full_disk_read_access");
    }
    let Ok(cwd) = req.action.cwd.to_abs_path() else {
        return skipped("local_working_directory_unavailable");
    };
    let check = codex_git_utils::historical_reversal_warnings(cwd.to_path_buf(), candidates);
    let checked = tokio::select! {
        _ = req.cancellation_token.cancelled() => return skipped("cancelled"),
        checked = tokio::time::timeout(Duration::from_millis(500), check) => checked,
    };
    let Ok(Ok(check)) = checked else {
        return skipped("history_unavailable_or_budget_exceeded");
    };
    let mut diagnostics = check.warnings.into_iter().map(|warning| {
        let mut warning = serde_json::to_value(warning).unwrap_or_default();
        warning["head"] = serde_json::json!(check.head);
        warning["scope"] = serde_json::json!("32 path-relevant first-parent commits within 30 days; same path, trimmed-line equality, not semantic equivalence");
        warning
    }).collect::<Vec<_>>();
    diagnostics.extend(check.exact.into_iter().map(|matched| serde_json::json!({
        "kind": "mechanical_patch_reversal",
        "advisory_only": true,
        "path": matched.path,
        "reversed_commit": matched.commit,
        "line": matched.line,
        "basis": "This replacement exactly reverses a hunk at the same location in the latest content change to this path."
    })));
    if !check.skipped.is_empty() || check.skipped_omitted > 0 {
        diagnostics.push(serde_json::json!({
            "kind": "historical_reversal_check_skipped", "advisory_only": true,
            "reason": "path_input_or_history_capture_limit", "paths": check.skipped,
            "omitted_path_count": check.skipped_omitted,
        }));
    }
    diagnostics
}

/// A failed intercepted patch reports what the apply_patch tool reports: the
/// exactness note, the committed-change inventory and, when the model can use
/// it through that tool, the retained retry receipt.
fn intercepted_patch_failure(
    output: ApplyPatchToolOutput,
    apply_patch_tool_offered: bool,
) -> FunctionCallError {
    let output = if apply_patch_tool_offered {
        output
    } else {
        output.with_retry(None)
    };
    let mut failure = output.failure().unwrap_or_else(||
        codex_protocol::tool_failure::ToolFailure::new(
            codex_protocol::tool_failure::ToolFailureCode::Failed, "Intercepted patch failed.",
        ));
    // Preserve the established mutation/recovery receipt through shell relay.
    // A capability refusal keeps the `denial_kind` the direct route reports.
    let receipt = output.code_mode_result(&ToolPayload::Custom { input: String::new() });
    let mut details = serde_json::json!({"patch_result": receipt});
    if let Some(kind) = failure.details.as_ref().and_then(|details| details.get("denial_kind")) {
        details["denial_kind"] = kind.clone();
    }
    failure.details = Some(details);
    mark_intercepted_patch_refusal(&mut failure);
    FunctionCallError::structured(failure)
}

/// A no-effects `InvalidInput` from an intercepted patch is the patch owner's
/// verdict on a command the shell tool's decoder accepted, so mark it as the
/// handler's own refusal. A direct-call dispatcher otherwise re-explains such a
/// failure from the shell tool's schema, which omits accepted compatibility
/// fields, and the model never sees the patch reason.
fn mark_intercepted_patch_refusal(failure: &mut codex_protocol::tool_failure::ToolFailure) {
    use codex_protocol::tool_failure::{ToolEffectsState, ToolFailure, ToolFailureCode};
    if failure.code != ToolFailureCode::InvalidInput || failure.effects != ToolEffectsState::None {
        return;
    }
    let Some(serde_json::Value::Object(marker)) =
        ToolFailure::handler_refusal(failure.code, String::new(), "intercepted_patch").details
    else {
        return;
    };
    if let Some(details) = failure.details.get_or_insert_with(|| serde_json::json!({})).as_object_mut() {
        details.extend(marker);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn intercept_apply_patch(
    is_validation: bool,
    command: &[String],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    turn_environment: TurnEnvironment,
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    tracker: Option<&SharedTurnDiffTracker>,
    call_id: &str,
    tool_name: &str,
    cancellation_token: tokio_util::sync::CancellationToken,
) -> Result<Option<FunctionToolOutput>, ApplyPatchInterceptionError> {
    if is_validation {
        return Ok(None);
    }
    // Identify patch commands without reading files so ordinary shell calls do not
    // wait for the patch gate. Verification below must run while holding the permit.
    // Like the apply_patch tool, the permit claims only this patch's endpoints when
    // they are safely narrow, so an approval wait does not hold every other patch.
    let patch_scope = codex_apply_patch::apply_patch_command_scope(command, cwd);
    // The router refuses an unauthorized apply_patch tool call before the workspace
    // wait, verification, safety assessment or approval. A patch relayed through a
    // shell tool passed that gate as a shell call, so give it the same refusal
    // here: otherwise a gate timeout, a patch error, a sandbox verdict or a user
    // prompt decides an unauthorized write first and the refusal is never recorded.
    let refusal_ctx = || ToolCtx {
        session: session.clone(),
        turn: turn.clone(),
        call_id: call_id.to_string(),
        tool_name: ToolName::plain(tool_name),
    };
    let scoped = patch_scope.is_some();
    if scoped {
        require_implementation_mode(turn.collaboration_mode.mode, "apply_patch")?;
    }
    if scoped
        && let Some(refusal) =
            ApplyPatchRuntime::assignment_refusal(&refusal_ctx(), &turn_environment).await
    {
        return Err(FunctionCallError::structured(refusal).into());
    }
    let workspace_operation_permit = if let Some((patch_cwd, hunks)) = patch_scope {
        acquire_patch_workspace(
            &turn_environment,
            &patch_cwd,
            native_addition_paths(&hunks).as_deref(),
            &cancellation_token,
            &turn.turn_timing_state,
            crate::scoped_workspace_gate::WorkspaceGateCall {
                tool_name: tool_name.to_string(),
                call_id: call_id.to_string(),
            },
        )
        .await.map_err(FunctionCallError::from)?
    } else {
        None
    };
    let sandbox = turn.file_system_sandbox_context(/*additional_permissions*/ None, cwd);
    let verified = codex_apply_patch::maybe_parse_apply_patch_verified_for_environment(
        command,
        cwd,
        fs,
        Some(&sandbox),
        &turn_environment.environment_id,
    )
    .await;
    // A patch command with no scope to claim (malformed, or a bare patch body)
    // waited for no gate and read no file above; it is refused the same way here.
    if !scoped
        && matches!(
            verified,
            codex_apply_patch::MaybeApplyPatchVerified::Body(_)
                | codex_apply_patch::MaybeApplyPatchVerified::CorrectnessError(_)
        )
        && let Some(refusal) =
            ApplyPatchRuntime::assignment_refusal(&refusal_ctx(), &turn_environment).await
    {
        return Err(FunctionCallError::structured(refusal).into());
    }
    match verified {
        codex_apply_patch::MaybeApplyPatchVerified::Body(changes) => {
            if !scoped {
                require_implementation_mode(turn.collaboration_mode.mode, "apply_patch")?;
            }
            let tool_ctx = refusal_ctx();
            let (changes, repair_note) = super::source_path_repair::prepare(
                changes, &tool_ctx, &turn_environment, &cancellation_token,
            ).await;
            let (approval_keys, effective_additional_permissions, file_system_sandbox_policy) =
                effective_patch_permissions(
                    session.as_ref(),
                    turn.as_ref(),
                    turn_environment.environment.approval_scope_id(),
                    &changes,
                    cwd,
                )
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "apply_patch cannot enforce filesystem permissions for the selected environment: {error}"
                    ))
                })?;
            let invocation =
                apply_patch::apply_patch(turn.as_ref(), &file_system_sandbox_policy, changes).await;
            match invocation {
                InternalApplyPatchInvocation::Output(item) => {
                    let content = item?;
                    Ok(Some(FunctionToolOutput::from_text(content, Some(true))))
                }
                InternalApplyPatchInvocation::DelegateToRuntime(apply) => {
                    let changes = convert_apply_patch_to_protocol(&apply.action);
                    let emitter = ToolEmitter::apply_patch_for_environment(
                        changes.clone(),
                        apply.auto_approved,
                        turn_environment.environment_id.clone(),
                    )
                    .with_captured_environment(&turn_environment);
                    let req = ApplyPatchRequest {
                        cancellation_token,
                        turn_environment,
                        action: apply.action,
                        file_paths: approval_keys,
                        changes,
                        exec_approval_requirement: apply.exec_approval_requirement,
                        permissions_preapproved: effective_additional_permissions
                            .permissions_preapproved,
                    };

                    let mut output = run_owned_patch(
                        req,
                        tool_ctx,
                        tracker.cloned(),
                        emitter,
                        workspace_operation_permit,
                    )
                    .await?;
                    append_path_repair_note(&mut output, repair_note.as_deref());
                    if !output.success {
                        return Err(intercepted_patch_failure(
                            output,
                            turn.model_info.apply_patch_tool_type.is_some(),
                        )
                        .into());
                    }
                    Ok(Some(FunctionToolOutput::from_text(output.model_text(), Some(true))))
                }
            }
        }
        codex_apply_patch::MaybeApplyPatchVerified::CorrectnessError(parse_error) => {
            Err(ApplyPatchInterceptionError::correctness(parse_error))
        }
        codex_apply_patch::MaybeApplyPatchVerified::ShellParseError(error) => {
            tracing::trace!("Failed to parse apply_patch input, {error:?}");
            Ok(None)
        }
        codex_apply_patch::MaybeApplyPatchVerified::NotApplyPatch => Ok(None),
    }
}

fn append_path_repair_note(output: &mut ApplyPatchToolOutput, note: Option<&str>) {
    if let Some(note) = note {
        output.text.push('\n');
        output.text.push_str(note);
    }
}

fn require_environment_id(
    parsed_environment_id: Option<&str>,
    allow_environment_id: bool,
) -> Result<Option<String>, FunctionCallError> {
    match parsed_environment_id {
        Some(_) if !allow_environment_id => Err(FunctionCallError::RespondToModel(
            "apply_patch environment selection is unavailable for this turn".to_string(),
        )),
        Some(environment_id) => Ok(Some(environment_id.to_string())),
        None => Ok(None),
    }
}
