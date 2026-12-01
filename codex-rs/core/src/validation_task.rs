//! Per-turn validation mode policy.

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::sandboxing::ToolCtx;

/// A distinct historical receipt, never an exec result with a fabricated exit
/// status. Keep its structured shape in Code Mode as well as direct delivery.
struct CompilationEvidenceOutput {
    inner: crate::tools::context::FunctionToolOutput,
    receipt: serde_json::Value,
}

impl codex_tools::ToolOutput for CompilationEvidenceOutput {
    fn log_preview(&self) -> String { self.receipt.to_string() }
    fn success_for_logging(&self) -> bool { true }
    fn sampling_request_signal(&self) -> Option<serde_json::Value> {
        let mut signal = self.receipt.clone();
        // Reuse delivers history, not a new check that can settle validation debt.
        signal["outcome"] = serde_json::json!("skipped");
        Some(signal)
    }
    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        self.inner.projection_metadata()
    }
    fn canonical_result(&self, _: &codex_tools::ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        Some(codex_tools::CanonicalToolResult::json(self.receipt.clone()))
    }
    fn to_response_item(&self, call_id: &str, payload: &codex_tools::ToolPayload)
        -> codex_protocol::models::ResponseInputItem
    { self.inner.to_response_item(call_id, payload) }
    fn code_mode_result(&self, _: &codex_tools::ToolPayload) -> serde_json::Value {
        self.receipt.clone()
    }
}

/// Historical proof supplied by the validation owner, not a command launch.
pub(crate) fn is_compilation_evidence_reuse(receipt: &serde_json::Value) -> bool {
    receipt["compilation_evidence_reused"] == true
        && receipt["status"] == "reused"
        && receipt["dependency_coverage"] == "complete"
        && receipt["execution_state"] == "not_started"
        && receipt["did_run"] == false
        && receipt["process_exited"] == false
        && receipt["exit_code"].is_null()
        && receipt["session_id"].is_null()
        && receipt["error"].is_null()
        && receipt["tool_failure"].is_null()
        && receipt["original_evidence"]["exit_code"] == 0
        && receipt["original_evidence"]["call_id"]
            .as_str()
            .is_some_and(|call_id| !call_id.is_empty())
}

pub(crate) struct ValidationPolicyRefusalOutput(crate::tools::context::FunctionToolOutput);

impl codex_tools::ToolOutput for ValidationPolicyRefusalOutput {
    fn log_preview(&self) -> String { self.0.log_preview() }
    fn success_for_logging(&self) -> bool { false }
    fn sampling_request_signal(&self) -> Option<serde_json::Value> {
        self.0.sampling_request_signal()
    }
    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        self.0.projection_metadata()
    }
    fn to_response_item(&self, call_id: &str, payload: &codex_tools::ToolPayload)
        -> codex_protocol::models::ResponseInputItem
    { self.0.to_response_item(call_id, payload) }
    fn code_mode_result(&self, _: &codex_tools::ToolPayload) -> serde_json::Value {
        use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
        let signal = serde_json::Value::Object(self.0.essential_inline.clone());
        let reason = signal["reason"].as_str().unwrap_or("Validation policy refused execution.");
        let mut failure = ToolFailure::no_effects(ToolFailureCode::PermissionDenied, reason);
        failure.details = Some(signal);
        serde_json::json!({ "tool_failure": failure })
    }
}

/// A policy refusal is not an execution failure or a busy validation lane.
pub(crate) fn policy_refusal(
    turn: &TurnContext,
    reason: impl Into<String>,
) -> ValidationPolicyRefusalOutput {
    let signal = serde_json::json!({
        "validation_policy_refusal": true,
        "mode": turn.validation_mode,
        "execution_state": "not_started",
        "status": "unvalidated",
        "reason": reason.into(),
    });
    let mut output = crate::tools::context::FunctionToolOutput::from_text(
        signal.to_string(), Some(false),
    ).with_sampling_request_signal(signal.clone());
    output.essential_inline = signal.as_object().cloned().unwrap_or_default();
    ValidationPolicyRefusalOutput(output)
}

pub(crate) fn mode_refusal(
    turn: &TurnContext,
    classification: codex_command_analysis::validation::ValidationPolicyClassification,
) -> Option<ValidationPolicyRefusalOutput> {
    if codex_command_analysis::validation::validation_policy_allows(classification) {
        return None;
    }
    Some(policy_refusal(
        turn,
        "Full .5 is the only validation policy. It does not permit tests, full test suites, or non-compilation checks outside applicable exceptions. No command was launched.",
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn reserve_policy(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    classification: codex_command_analysis::validation::ValidationPolicyClassification,
    declared: bool,
    selection: String,
    execution_scope: &str,
    source_revision: Option<&str>,
    environment_id: &str,
    cwd: &codex_utils_path_uri::PathUri,
    command: &[String],
    allow_interruption_retry: bool,
    environment: &std::collections::HashMap<String, String>,
    fs: &dyn codex_exec_server::ExecutorFileSystem,
) -> Result<Option<codex_command_analysis::command_preflight::FullSuitePermit>, Box<dyn codex_tools::ToolOutput>> {
    use codex_command_analysis::validation::ValidationPolicyClassification as Class;
    if classification == Class::ReadOnly { return Ok(None); }
    if let Some(refusal) = mode_refusal(turn, classification) { return Err(Box::new(refusal)); }
    if !declared && !classification.is_validation() {
        return Ok(None);
    }
    let sandbox = turn.file_system_sandbox_context(None, cwd);
    let before_observation = turn.full_suite_budget.compilation_edit_clock();
    let closed = if classification == Class::TargetedCompilation
        && environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
    {
        closed_syntax_inputs(command, cwd, environment, fs, &sandbox).await
    } else { None };
    let (revision, may_reuse) = if let Some(paths) = closed {
        let named = paths;
        let fingerprints = compilation_reuse_fingerprints(fs, &sandbox, &named).await;
        // A regular-file check or checksum can fail independently for either
        // input. A matching subset on return does not prove a closed launch.
        let closed = named.iter().all(|path| fingerprints.contains_key(path));
        let scope = serde_json::json!([environment_id, execution_scope, command, sandbox]).to_string();
        let revision = turn.full_suite_budget.compilation_revision(
            &scope, environment_id, &named, closed, fingerprints,
        );
        match turn.full_suite_budget.bind_compilation_reuse(
            &revision, &scope, environment_id, command, before_observation,
        ) {
            Some(bound) => (bound, true),
            None => (revision, false),
        }
    } else if classification == Class::TargetedCompilation {
        // Cache invalidation is not source-change evidence. Keep it for other
        // command observations, but use exact edits/named inputs for repairs.
        let source_selection = codex_command_analysis::validation::compilation_source_selection(&selection);
        let unambiguous = command.split_first().is_some_and(|(program, args)|
            codex_shell_command::validation::validation_resource_cwd_is_unambiguous(program, args));
        let wrapper_context = if unambiguous {
            codex_command_analysis::validation::compilation_wrapper_context(command)
        } else { Vec::new() };
        let scope = if wrapper_context.is_empty() {
            serde_json::json!([environment_id, execution_scope, source_selection])
        } else {
            use sha2::Digest as _;
            // Inline env assignments may contain secrets. Persist only a digest.
            let context_hash = hex::encode(sha2::Sha256::digest(
                serde_json::json!(wrapper_context).to_string().as_bytes(),
            ));
            serde_json::json!([environment_id, execution_scope, source_selection, context_hash])
        }.to_string();
        let native_cwd = (environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID)
            .then(|| cwd.to_abs_path().ok()).flatten();
        let explicit_inputs = if !unambiguous { Some(Vec::new()) } else {
            codex_command_analysis::validation::explicit_compilation_inputs(&selection, command).map(|paths|
                paths.into_iter().map(|path| match native_cwd.as_ref() {
                    Some(base) => codex_utils_absolute_path::AbsolutePathBuf::resolve_literal_path_against_base(path, base)
                        .to_path_buf(),
                    None if path.has_root() => path,
                    None => std::path::PathBuf::from(cwd.inferred_native_path_string()).join(path),
                }).collect::<Vec<_>>())
        };
        let mut paths = explicit_inputs.clone().unwrap_or_default();
        let mut fingerprints = if native_cwd.is_some() && !paths.is_empty() {
            let paths = paths.clone();
            tokio::task::spawn_blocking(move || crate::git_workspace::compilation_input_fingerprints(paths))
                .await.unwrap_or_default()
        } else { Default::default() };
        if explicit_inputs.is_none() && unambiguous
            && let Some(cwd) = native_cwd.as_ref()
        {
            let (selection, command, cwd) = (selection.clone(), command.to_vec(), cwd.to_path_buf());
            let environment = environment.clone();
            if let Ok(Some((named, current))) = tokio::task::spawn_blocking(move || {
                let cwd = codex_command_analysis::validation::compilation_cargo_cwd(&command, &cwd)?;
                let sources = codex_command_analysis::command_preflight::compilation_sources(
                    &selection, &cwd, &environment,
                )?;
                if sources.target_enumeration_errors != 0 {
                    tracing::debug!(errors = sources.target_enumeration_errors,
                        "Cargo repair input enumeration incomplete; retaining only observed source evidence");
                }
                crate::git_workspace::compilation_rust_inputs(sources.manifests, sources.roots)
            }).await {
                paths = named;
                fingerprints = current;
            }
        }
        // These fingerprints can establish a repair, not reusable success.
        // Do not deserialize the potentially large graph just to reject reuse.
        (turn.full_suite_budget.compilation_revision(
            &scope, environment_id, &paths, explicit_inputs.is_some(), fingerprints,
        ), false)
    } else {
        let epoch = session.services.command_execution
            .observe_repository_revision(&turn.sub_id, 0).await;
        (serde_json::json!([source_revision, epoch]).to_string(), false)
    };
    if may_reuse
        && let Some(evidence) = turn.full_suite_budget.reusable_compilation_evidence(&revision)
    {
        let signal = serde_json::json!({
            "compilation_evidence_reused": true,
            "execution_state": "not_started",
            "did_run": false,
            "process_exited": false,
            "exit_code": null,
            "output": "",
            "output_complete": false,
            "output_reduced": false,
            "raw_output_artifact_retention_limit_hit": false,
            "status": "reused",
            "dependency_coverage": "complete",
            "original_evidence": evidence,
            "notice": "No command was launched. This is the original successful compilation receipt, not a fresh execution or artifact.",
        });
        let mut output = crate::tools::context::FunctionToolOutput::from_text(
            signal.to_string(), Some(true),
        ).with_sampling_request_signal(signal.clone());
        output.essential_inline = signal.as_object().cloned().unwrap_or_default();
        return Err(Box::new(CompilationEvidenceOutput { inner: output, receipt: signal }));
    }
    turn.full_suite_budget.reserve_policy(
        reservation_owner(session, turn, call_id),
        serde_json::json!([execution_scope, selection]).to_string(), revision,
        classification == Class::TargetedCompilation,
        allow_interruption_retry.then_some(command),
    ).map(Some).map_err(|reason| crate::tools::context::boxed_tool_output(policy_refusal(turn, reason)))
}

/// CommonJS syntax checking consumes one source without executing its imports.
/// Other compiler graphs (Cargo macros/build scripts, Java/TS resolution, Python
/// startup/imports, shell profiles and remote tools) are not closed by the named
/// repair graph. Do not promote those observations to reusable passing proof.
async fn closed_syntax_inputs(
    command: &[String], cwd: &codex_utils_path_uri::PathUri,
    environment: &std::collections::HashMap<String, String>,
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
) -> Option<Vec<std::path::PathBuf>> {
    let [program, flag, source] = command else { return None; };
    let tool = std::path::PathBuf::from(program);
    if !tool.is_absolute() || !tool.file_name()?.to_str()?.eq_ignore_ascii_case("node.exe")
        || !matches!(flag.as_str(), "--check" | "-c")
        || environment.iter().any(|(key, value)| !value.is_empty()
            // This is Codex's Node REPL browser trust metadata, not a Node.js
            // startup setting. Do not disable proof on an ordinary agent launch.
            && !key.eq_ignore_ascii_case("NODE_REPL_TRUSTED_BROWSER_CLIENT_SHA256S")
            && (key.to_ascii_uppercase().starts_with("NODE_")
                || key.eq_ignore_ascii_case("OPENSSL_CONF")))
    { return None; }
    // Node treats "-" as stdin and leading dashes as options. Check the
    // operand, not the extension of whatever it happens to resolve to.
    use std::path::{Component, Path};
    let source_path = Path::new(source);
    if source.starts_with('-') || source_path.extension()?.to_str()? != "cjs"
        || (!source_path.is_absolute()
            && (source_path.has_root() || matches!(source_path.components().next(), Some(Component::Prefix(_)))))
        || source_path.components().chain(tool.components()).any(|part| part == Component::ParentDir)
    {
        return None;
    }
    let source = codex_utils_absolute_path::AbsolutePathBuf::resolve_literal_path_against_base(
        source_path, cwd.to_abs_path().ok()?,
    );
    let tool = codex_utils_absolute_path::AbsolutePathBuf::try_from(tool).ok()?;
    for path in [&source, &tool] {
        let canonical = fs.canonicalize(
            &codex_utils_path_uri::PathUri::from_abs_path(path), Some(sandbox),
        ).await.ok()?.to_abs_path().ok()?;
        // The command still opens the original paths. Never fingerprint a
        // different canonical target and assume the launch followed that alias.
        if &canonical != path { return None; }
    }
    Some(vec![source.to_path_buf(), tool.to_path_buf()])
}

async fn compilation_reuse_fingerprints(
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
    paths: &[std::path::PathBuf],
) -> std::collections::BTreeMap<std::path::PathBuf, String> {
    let mut result = std::collections::BTreeMap::new();
    let mut remaining = 256 * 1024 * 1024u64;
    for path in paths.iter().take(256) {
        let Ok(absolute) = codex_utils_absolute_path::AbsolutePathBuf::try_from(path.clone()) else { continue; };
        let uri = codex_utils_path_uri::PathUri::from_abs_path(&absolute);
        let Ok(metadata) = fs.get_metadata(&uri, Some(sandbox)).await else { continue; };
        if !metadata.is_file || metadata.size > remaining.min(128 * 1024 * 1024) { continue; }
        // The existing filesystem owner checks opened-object and path revision
        // stability while streaming; no raw input bytes or native bypass here.
        if let Ok(Some(digest)) = fs.checksum_file(&uri, false, Some(sandbox)).await
            && digest.file_bytes <= remaining.min(128 * 1024 * 1024)
        {
            remaining -= digest.file_bytes;
            result.insert(path.clone(), codex_agent_task_store::NativeCommandResult::input_fingerprint(&digest));
        }
    }
    result
}

pub(crate) enum NativeValidationTarget {
    Parent(codex_agent_task_store::AttemptId),
    Worker(codex_agent_task_store::AgentTaskBinding),
}

/// The direct handler keeps custody until the exact process is promoted into
/// the managed store. Then its exit watcher is the only proof producer.
pub(crate) enum ExecValidationOwner {
    Direct(Option<Vec<NativeValidationTarget>>),
    Watcher,
}

impl ExecValidationOwner {
    pub(crate) fn transfer_to_watcher(&mut self) -> Option<Vec<NativeValidationTarget>> {
        match self {
            Self::Direct(Some(_)) => {
                let Self::Direct(targets) = std::mem::replace(self, Self::Watcher) else {
                    unreachable!("only direct validation ownership can transfer");
                };
                targets
            }
            Self::Direct(None) | Self::Watcher => None,
        }
    }
}

pub(crate) struct ExecCompilationProof {
    receipt_id: String,
    criterion_evidence: Option<codex_agent_task_store::CriterionEvidenceRef>,
    raw_output_artifact: crate::tools::command_output_artifact::RawOutputArtifact,
}

impl ExecCompilationProof {
    pub(crate) fn attach(&self, response: &mut crate::tools::context::ExecCommandToolOutput) {
        response.validation_receipt_id = Some(self.receipt_id.clone());
        response.criterion_evidence.clone_from(&self.criterion_evidence);
        response.raw_output_artifact = Some(self.raw_output_artifact.clone());
    }
}

pub(crate) async fn retain_exec_compilation(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    response: &mut crate::tools::context::ExecCommandToolOutput,
    environment: &crate::session::turn_context::TurnEnvironment,
    cwd: &codex_utils_path_uri::PathUri,
    validation_targets: Option<Vec<NativeValidationTarget>>,
) {
    if response.exit_code != Some(0) || !response.process_exited || response.error.is_some()
        || response.process_id.is_some()
    {
        return;
    }
    let Some(output) = response.process_output.as_deref() else { return; };
    if let Some(proof) = retain_compilation_success(
        session, turn, call_id, environment, cwd, output, &mut response.raw_output_artifact,
        response.session_capabilities.as_ref().map(|caps| caps.incarnation),
        response.wall_time, validation_targets, || true,
    ).await {
        proof.attach(response);
    }
}

/// Finalize only on the direct response or the launch's exclusive exit watcher.
/// The original reservation supplies the argv and pre-launch source/binary
/// fingerprints. Neither an observer's turn nor a claimed command can bind proof.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn retain_compilation_success(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    environment: &crate::session::turn_context::TurnEnvironment,
    cwd: &codex_utils_path_uri::PathUri,
    output: &crate::unified_exec::ProcessOutputSnapshot,
    raw_output_artifact: &mut Option<crate::tools::command_output_artifact::RawOutputArtifact>,
    incarnation: Option<uuid::Uuid>,
    duration: std::time::Duration,
    validation_targets: Option<Vec<NativeValidationTarget>>,
    still_passed: impl Fn() -> bool,
) -> Option<ExecCompilationProof> {
    if !output.output_closed || !output.aggregated_output_is_exact || !still_passed() {
        return None;
    }
    let owner = reservation_owner(session, turn, call_id);
    let paths = turn.full_suite_budget.compilation_evidence_inputs(&owner)?;
    if !raw_output_artifact.as_ref().is_some_and(|artifact| artifact.capture_finalized_complete()) {
        *raw_output_artifact = Some(crate::tools::command_output_artifact::create_raw_output_artifact(
            turn.config.codex_home.as_path(), &session.thread_id().to_string(),
            &output.aggregated_output,
        ).await);
    }
    let raw_artifact = raw_output_artifact.as_ref()?;
    let reference = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(
        Some(raw_artifact),
    );
    if reference["capture_complete"] != true {
        return None;
    }
    let sandbox = turn.file_system_sandbox_context(None, cwd);
    let current = compilation_reuse_fingerprints(
        environment.environment.get_filesystem().as_ref(), &sandbox, &paths,
    ).await;
    if !still_passed() {
        return None;
    }
    let receipt = serde_json::json!({
        "call_id": call_id, "exit_code": 0, "output_reference": reference, "incarnation": incarnation,
    });
    turn.full_suite_budget.record_compilation_success(&owner, current.clone(), receipt);
    let validation_targets = validation_targets?;
    let settled = turn.full_suite_budget.owned_compilation_success(&owner)?;
    let argv = settled.get("argv").cloned()
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())?;
    let proof = codex_agent_task_store::NativeCommandResult {
        kind: "native_command_execution_v1".into(), argv, call_id: call_id.into(),
        status: codex_agent_task_store::ValidationCallStatus::Succeeded,
        duration_ms: duration.as_millis().min(u128::from(u64::MAX)) as u64,
        input_fingerprints: current,
    };
    let canonical = codex_tools::CanonicalToolResult::json(serde_json::json!(proof));
    let thread = session.thread_id().to_string();
    let artifact = crate::tools::command_output_artifact::create_durable_receipt_artifact(
        turn.config.codex_home.as_path(), &thread, &canonical,
    ).await;
    if !artifact.complete || !still_passed() {
        return None;
    }
    let receipt_id = artifact.artifact_id()?;
    let mut references = Vec::new();
    if !validation_targets.is_empty()
        && let Some(store) = session.services.agent_control.task_coordinator().store()
    {
        for target in &validation_targets {
            let (root, worker, attempt) = match target {
                NativeValidationTarget::Parent(attempt) => (thread.as_str(), None, *attempt),
                NativeValidationTarget::Worker(binding) => (
                    binding.root_session_id.as_str(), Some(thread.as_str()), binding.attempt_id,
                ),
            };
            match store.record_native_validation_evidence(root, worker, attempt, proof.clone()).await {
                Ok(Some(reference)) => references.push(reference),
                Ok(None) | Err(codex_agent_task_store::StoreError::AttemptNotActive(_)) => {},
                Err(error) => tracing::warn!(%error, "native validation proof was not retained for the assigned attempt"),
            }
        }
    }
    Some(ExecCompilationProof {
        receipt_id,
        criterion_evidence: if references.len() == 1 { references.pop() } else { None },
        raw_output_artifact: raw_artifact.clone(),
    })
}

pub(crate) async fn native_validation_targets(
    session: &Session,
    turn: &TurnContext,
) -> Vec<NativeValidationTarget> {
    let thread = session.thread_id().to_string();
    let coordinator = session.services.agent_control.task_coordinator();
    let Some(root) = coordinator.root_session_id() else { return Vec::new(); };
    if root != thread {
        // A worker can only settle the attempt captured for this turn. Never
        // enumerate siblings or follow a replacement binding after launch.
        return coordinator.binding_for_turn(turn)
            .filter(|binding| binding.root_session_id == root
                && binding.thread_id.as_deref() == Some(thread.as_str()))
            .map(NativeValidationTarget::Worker)
            .into_iter()
            .collect();
    }
    let Some(store) = coordinator.store() else { return Vec::new(); };
    match store.native_validation_targets(&root).await {
        Ok(targets) => targets.into_iter().map(NativeValidationTarget::Parent).collect(),
        Err(error) => {
            tracing::warn!(%error, "cannot bind parent workload to active attempts");
            Vec::new()
        }
    }
}

pub(crate) fn reservation_owner(session: &Session, turn: &TurnContext, call: &str) -> String {
    format!("{}:{}:{call}", session.thread_id(), turn.sub_id)
}

pub(crate) async fn acquire_execution_resources(
    ctx: &ToolCtx,
    command: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<Option<crate::validation_resources::ValidationResourceLease>, String> {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    if !ctx.turn.full_suite_budget.reserved_for(&owner)
        && !ctx.turn.full_suite_budget.started_for(&owner)
    {
        return Ok(None);
    }
    let Some(cwd) = cwd else { return Ok(None); };
    crate::validation_resources::acquire_python_test_resource(command, cwd).await
}

/// Checkpoint consumption before launch. Only proven nonexecution permits retry.
pub(crate) async fn begin_policy_attempt(ctx: &ToolCtx) -> Result<(), String> {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    let budget = &ctx.turn.full_suite_budget;
    if !budget.reserved_for(&owner) && !budget.started_for(&owner) {
        return Ok(());
    }
    let checkpoint = budget.owned_checkpoint_guard().await;
    if budget.started_for(&owner) {
        return Err("Validation already crossed the possible-start boundary for this call; retain its result or resume its live process instead of relaunching.".into());
    }
    if !budget.reserved_for(&owner) {
        return Ok(());
    }
    budget.start(&owner)?;
    let session = std::sync::Arc::clone(&ctx.session);
    let turn = std::sync::Arc::clone(&ctx.turn);
    let call_id = ctx.call_id.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (launch_tx, launch_rx) = tokio::sync::oneshot::channel();
    // Once started, the checkpoint owner must outlive a cancelled observer.
    // Finish any accepted writes before publishing the compensating checkpoint.
    drop(ctx.session.terminal_tasks.spawn(async move {
        let _checkpoint = checkpoint;
        match persist_policy_checkpoint(&session, &turn).await {
            Ok(()) => {
                if ready_tx.send(Ok(())).is_ok() && launch_rx.await.is_ok() {
                    return;
                }
                settle_policy_attempt_not_spawned(&session, &turn, &owner, &call_id).await;
            }
            Err(error) => {
                settle_policy_attempt_not_spawned(&session, &turn, &owner, &call_id).await;
                let _ = ready_tx.send(Err(error));
            }
        }
    }));
    let owner_stopped = || "validation admission checkpoint owner stopped before launch".to_string();
    ready_rx.await.map_err(|_| owner_stopped())??;
    // No suspension between accepting launch custody and returning to the
    // runtime. After this handoff only the launcher can prove nonexecution.
    launch_tx.send(()).map_err(|_| owner_stopped())?;
    Ok(())
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "The checkpoint guard serializes the budget transition with its durable publication"
)]
pub(crate) async fn policy_attempt_not_started(ctx: &ToolCtx) {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    if !ctx.turn.full_suite_budget.started_for(&owner) {
        return;
    }
    let _checkpoint = ctx.turn.full_suite_budget.checkpoint_guard().await;
    settle_policy_attempt_not_spawned(&ctx.session, &ctx.turn, &owner, &ctx.call_id).await;
}

/// The caller holds the shared checkpoint guard and has proved nonexecution.
async fn settle_policy_attempt_not_spawned(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    owner: &str,
    call_id: &str,
) {
    turn.full_suite_budget.acknowledge_not_spawned(owner);
    let root_result = session.services.agent_control.persist_root_validation_checkpoint(turn).await;
    // An unavailable root must not prevent correcting the local recorded copy.
    let local_result = persist_local_policy_checkpoint(session, turn).await;
    for error in [root_result, local_result].into_iter().filter_map(Result::err) {
        tracing::warn!(
            %error,
            %call_id,
            "failed to persist the validation attempt as not spawned"
        );
    }
}

/// Only the original command's terminal owner may publish retry eligibility.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Serializes confirmed interruption with validation launch checkpoints"
)]
pub(crate) async fn policy_attempt_interrupted(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    call_id: &str,
) {
    let _checkpoint = turn.full_suite_budget.checkpoint_guard().await;
    let owner = reservation_owner(session, turn, call_id);
    if turn.full_suite_budget.confirm_compilation_interruption(&owner) {
        let root_result = session.services.agent_control.persist_root_validation_checkpoint(turn).await;
        let local_result = persist_local_policy_checkpoint(session, turn).await;
        for error in [root_result, local_result].into_iter().filter_map(Result::err) {
            tracing::warn!(%error, %call_id, "failed to persist confirmed validation interruption");
        }
    }
}

async fn persist_policy_checkpoint(session: &Session, turn: &std::sync::Arc<TurnContext>) -> Result<(), String> {
    session.services.agent_control.persist_root_validation_checkpoint(turn).await?;
    persist_local_policy_checkpoint(session, turn).await
}

async fn persist_local_policy_checkpoint(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
) -> Result<(), String> {
    let item = turn.to_turn_context_item_async().await;
    // This checkpoint gates an external effect and is read again on resume.
    // Readable bytes alone are not enough to publish its admission.
    session.persist_rollout_items_then_sync(&[
        codex_protocol::protocol::RolloutItem::TurnContext(item),
    ]).await.map_err(|error| format!("validation admission checkpoint failed before launch: {error}"))
}
