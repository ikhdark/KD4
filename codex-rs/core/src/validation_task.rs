//! Per-turn validation mode policy.

mod compilation_inputs;
pub(crate) use compilation_inputs::compilation_input_fingerprints;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::sandboxing::ToolCtx;
use codex_code_mode::command_outcome::{DependencyCoverage, ValidationReceiptStatus};
use codex_tools::ToolOutputProjectionRange;

const MAX_FAILURE_DIAGNOSTIC_BYTES: usize = 12 * 1024;
const MAX_FAILURE_DIAGNOSTIC_LINES: usize = 200;

struct DiagnosticWindow {
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
}

impl DiagnosticWindow {
    fn range(&self, id: &str) -> Option<ToolOutputProjectionRange> {
        (!id.is_empty() && self.end > self.start).then(|| ToolOutputProjectionRange {
            id: id.to_string(),
            start_line: self.start_line,
            end_line: self.end_line,
        })
    }
}

fn diagnostic_window(text: &str) -> DiagnosticWindow {
    use std::collections::VecDeque;
    let mut tail = VecDeque::new();
    let mut offset = 0;
    let mut line_count = 0;
    let mut found_critical = false;
    let (mut start, mut end, mut start_line, mut end_line) = (0, 0, 1, 0);
    for line in text.split_inclusive('\n') {
        line_count += 1;
        let next = offset + line.len();
        if !found_critical {
            tail.push_back((offset, line_count));
            while tail.front().is_some_and(|&(first, number)| {
                next - first > MAX_FAILURE_DIAGNOSTIC_BYTES
                    || line_count - number >= MAX_FAILURE_DIAGNOSTIC_LINES
            }) {
                tail.pop_front();
            }
            if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                found_critical = true;
                start = offset;
                end = start;
                start_line = line_count;
                end_line = line_count - 1;
            }
        }
        if found_critical
            && end == offset
            && next - start <= MAX_FAILURE_DIAGNOSTIC_BYTES
            && line_count - start_line < MAX_FAILURE_DIAGNOSTIC_LINES
        {
            end = next;
            end_line = line_count;
        }
        offset = next;
    }
    if text.len() <= MAX_FAILURE_DIAGNOSTIC_BYTES && line_count <= MAX_FAILURE_DIAGNOSTIC_LINES {
        (start, end, start_line, end_line) = (0, text.len(), 1, line_count);
    } else if !found_critical {
        (start, start_line) = tail.front().copied().unwrap_or((text.len(), line_count + 1));
        (end, end_line) = (text.len(), line_count);
    }
    DiagnosticWindow { start, end, start_line, end_line }
}

pub(crate) fn validation_diagnostic_range(
    id: &str,
    canonical_output: &[u8],
) -> Option<ToolOutputProjectionRange> {
    if id.is_empty() || canonical_output.is_empty() {
        return None;
    }
    diagnostic_window(std::str::from_utf8(canonical_output).ok()?).range(id)
}

/// Historical proof supplied by the validation owner, not a command launch.
pub(crate) fn is_compilation_evidence_reuse(receipt: &serde_json::Value) -> bool {
    receipt["compilation_evidence_reused"] == true
        && receipt["status"] == ValidationReceiptStatus::Reused.as_str()
        && receipt["dependency_coverage"] == DependencyCoverage::Complete.as_str()
        && receipt["execution_state"] == codex_code_mode::command_outcome::ExecutionState::NotStarted.as_str()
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
        "execution_state": codex_code_mode::command_outcome::ExecutionState::NotStarted,
        "status": ValidationReceiptStatus::Unvalidated.as_str(),
        "reason": reason.into(),
    });
    let mut output = crate::tools::context::FunctionToolOutput::from_text(
        signal.to_string(), Some(false),
    ).with_sampling_request_signal(signal.clone());
    output.essential_inline = signal.as_object().cloned().unwrap_or_default();
    ValidationPolicyRefusalOutput(output)
}

/// Enforce Full .5 before reservation, including on repaired invocations.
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
    allow_native_analysis: bool,
    fs: &dyn codex_exec_server::ExecutorFileSystem,
) -> Result<Option<codex_command_analysis::command_preflight::FullSuitePermit>, Box<dyn codex_tools::ToolOutput>> {
    use codex_command_analysis::validation::ValidationPolicyClassification as Class;
    if let Some(reason) = classification.full_dot_five_refusal() {
        return Err(Box::new(policy_refusal(turn, reason)));
    }
    if classification == Class::ReadOnly { return Ok(None); }
    if !declared && !classification.is_validation() {
        return Ok(None);
    }
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let before_observation = turn.full_suite_budget.compilation_edit_clock();
    let observed_at = std::time::SystemTime::now();
    let mut raw_inputs = None;
    let receipt_inputs = if classification == Class::TargetedCompilation
        && turn.file_system_sandbox_policy().has_full_disk_read_access()
    {
        node_syntax_receipt_inputs(command, cwd, environment, fs, &sandbox).await
    } else { None };
    let revision = if let Some(named) = receipt_inputs {
        let (fingerprints, bytes) = compilation_reuse_fingerprints(fs, &sandbox, &named).await;
        raw_inputs = Some(bytes);
        // A fresh command receipt still requires both named inputs. These
        // fingerprints do not close Node startup: an unset OPENSSL_CONF can
        // select default configuration and its dependencies, and supported
        // behavior for an empty value is build-dependent. Never use this
        // binding to skip a Node command.
        let all_named_observed = named.iter().all(|path| fingerprints.contains_key(path));
        let scope = serde_json::json!([environment_id, execution_scope, command, sandbox]).to_string();
        let revision = turn.full_suite_budget.compilation_revision(
            &scope, environment_id, &named, all_named_observed, fingerprints,
        );
        turn.full_suite_budget.bind_compilation_reuse(
            &revision, &scope, environment_id, command, before_observation,
        ).unwrap_or(revision)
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
        let native_cwd = cwd.to_abs_path().map_err(|_| {
            crate::tools::context::boxed_tool_output(policy_refusal(turn, "validation working directory is not a native absolute path"))
        })?;
        let mut typescript = None;
        let explicit_inputs = if !unambiguous { Some(Vec::new()) } else {
            codex_command_analysis::validation::compilation_input_spec(&selection, command).and_then(|spec| {
                typescript = spec.typescript;
                spec.paths.into_iter().map(|path| {
                    codex_utils_absolute_path::AbsolutePathBuf::try_resolve_literal_path_against_base(path, &native_cwd)
                        .ok().map(|absolute| absolute.to_path_buf())
                }).collect::<Option<Vec<_>>>()
            })
        };
        // Exact edits remain usable without host access. Never substitute local
        // file bytes or a local Cargo graph for a restricted or remote workspace.
        let mut paths = explicit_inputs.clone().unwrap_or_default();
        let mut closed_inputs = explicit_inputs.is_some() && typescript.is_none();
        let mut fingerprints = None;
        if allow_native_analysis && let Some(options) = typescript && explicit_inputs.is_some() {
            let cwd = native_cwd.to_path_buf();
            let roots = paths.clone();
            if let Ok((named, current)) = tokio::task::spawn_blocking(move ||
                compilation_inputs::compilation_typescript_inputs(options, &cwd, roots)
            ).await {
                if let Some(named) = named {
                    paths = named;
                    closed_inputs = true;
                }
                fingerprints = Some(current);
            }
        }
        // An incomplete graph cannot prove closure, but explicit roots can
        // still prove a repair even if transitive discovery exceeded its budget.
        let mut fingerprints = match fingerprints {
            Some(current) => current,
            None if allow_native_analysis && !paths.is_empty() => {
                let roots = paths.clone();
                tokio::task::spawn_blocking(move || compilation_input_fingerprints(roots))
                    .await.unwrap_or_default()
            }
            None => Default::default(),
        };
        if allow_native_analysis && explicit_inputs.is_none() && unambiguous {
            let (selection, command, cwd) = (selection.clone(), command.to_vec(), native_cwd.to_path_buf());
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
                compilation_inputs::compilation_rust_inputs(sources.manifests, sources.roots)
            }).await {
                paths = named;
                fingerprints = current;
            }
        }
        // These fingerprints can establish a repair, not reusable success.
        turn.full_suite_budget.compilation_revision(
            &scope, environment_id, &paths, closed_inputs, fingerprints,
        )
    } else {
        let epoch = session.services.command_execution
            .observe_repository_revision(&turn.sub_id, 0).await;
        serde_json::json!([source_revision, epoch]).to_string()
    };
    let permit = turn.full_suite_budget.reserve_policy(
        reservation_owner(session, turn, call_id),
        serde_json::json!([execution_scope, selection]).to_string(), revision,
        classification == Class::TargetedCompilation,
        allow_interruption_retry.then_some(command),
    ).map_err(|reason| crate::tools::context::boxed_tool_output(policy_refusal(turn, reason)))?;
    if classification == Class::TargetedCompilation
        && allow_native_analysis && environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
    {
        if let Some(binding) = codex_protocol::validation::NativeValidation::parse(command)
            && !matches!(binding, codex_protocol::validation::NativeValidation::Syntax(_))
            && turn.file_system_sandbox_policy().has_full_disk_read_access()
            && let Some(named) = codex_agent_task_store::NativeCommandResult::project_operands(
                command, fs, Some(&sandbox), turn.config.cwd.as_path(),
            ).await
        {
            let named = named.into_iter().collect::<Vec<_>>();
            let (hashes, _) = compilation_reuse_fingerprints(fs, &sandbox, &named).await;
            if hashes.len() == named.len() {
                permit.bind_project_receipt(command, environment_id, before_observation, hashes);
            }
        }
        crate::tools::handlers::workspace::compilation::remember(turn, call_id, observed_at, raw_inputs);
    }
    Ok(Some(permit))
}

/// Identify the named source and executable for a freshly executed Node
/// syntax-check receipt. They do not prove that Node's startup inputs are closed.
async fn node_syntax_receipt_inputs(
    command: &[String], cwd: &codex_utils_path_uri::PathUri,
    environment: &std::collections::HashMap<String, String>,
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
) -> Option<Vec<std::path::PathBuf>> {
    let (tool, source_path) = codex_agent_task_store::NativeCommandResult::closed_syntax_operands(command)?;
    if environment.iter().any(|(key, value)| !value.is_empty()
        // This is Codex's Node REPL browser trust metadata, not a Node.js
        // startup setting. It does not disqualify fresh receipt binding.
        && !key.eq_ignore_ascii_case("NODE_REPL_TRUSTED_BROWSER_CLIENT_SHA256S")
        && (key.to_ascii_uppercase().starts_with("NODE_")
            || key.eq_ignore_ascii_case("OPENSSL_CONF")))
    {
        return None;
    }
    let source = codex_utils_absolute_path::AbsolutePathBuf::resolve_literal_path_against_base(
        source_path, cwd.to_abs_path().ok()?,
    );
    let tool = codex_utils_absolute_path::AbsolutePathBuf::try_from(tool.to_path_buf()).ok()?;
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

type InputHashes = std::collections::BTreeMap<std::path::PathBuf, String>;

async fn compilation_reuse_fingerprints(
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
    paths: &[std::path::PathBuf],
) -> (InputHashes, InputHashes) {
    let mut result = std::collections::BTreeMap::new();
    let mut bytes = std::collections::BTreeMap::new();
    let mut remaining = 256 * 1024 * 1024u64;
    for path in paths.iter().take(256) {
        let Ok(absolute) = codex_utils_absolute_path::AbsolutePathBuf::try_from(path.clone()) else { continue; };
        let uri = codex_utils_path_uri::PathUri::from_abs_path(&absolute);
        let Ok(metadata) = fs.get_metadata(&uri, Some(sandbox)).await else { continue; };
        let limit = remaining.min(128 * 1024 * 1024);
        if !metadata.is_file || metadata.size > limit { continue; }
        // The existing filesystem owner checks opened-object and path revision
        // stability while streaming; no raw input bytes or native bypass here.
        if let Ok(Some(digest)) = fs.checksum_file(&uri, false, Some(sandbox)).await
            && digest.file_bytes <= limit
        {
            remaining -= digest.file_bytes;
            result.insert(path.clone(), codex_agent_task_store::NativeCommandResult::input_fingerprint(&digest));
            bytes.insert(path.clone(), digest.sha256);
        }
    }
    (result, bytes)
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
    validation_targets: Option<Vec<NativeValidationTarget>>,
) {
    if response.exit_code != Some(0) || !response.process_exited || response.error.is_some()
        || response.process_id.is_some()
    {
        return;
    }
    let Some(output) = response.process_output.as_deref() else { return; };
    if let Some(proof) = retain_compilation_success(
        session, turn, call_id, environment, output, &mut response.raw_output_artifact,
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
    if !raw_output_artifact.as_ref().is_some_and(codex_tool_artifacts::RawOutputArtifact::capture_finalized_complete) {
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
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let (current, _) = compilation_reuse_fingerprints(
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
        kind: codex_agent_task_store::NativeCommandResult::KIND.into(), argv, call_id: call_id.into(),
        status: codex_agent_task_store::ValidationCallStatus::Succeeded,
        duration_ms: duration.as_millis().min(u128::from(u64::MAX)) as u64,
        input_fingerprints: current,
    };
    // Do not publish an ID for a receipt the task and plan owners would reject.
    if !proof.is_success(call_id) { return None; }
    if let Some(binding) = codex_protocol::validation::NativeValidation::parse(&proof.argv)
        && !matches!(binding, codex_protocol::validation::NativeValidation::Syntax(_))
    {
        proof.verify_current(
            &proof.argv, environment.native_cwd().as_path(), turn.config.cwd.as_path(), Some(&sandbox),
        ).await.ok()?;
        if !still_passed() { return None; }
    }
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

// A preliminary lookup only. Recheck the state under the checkpoint guard before launch.
fn policy_attempt_owner(ctx: &ToolCtx) -> Option<String> {
    let owner = reservation_owner(&ctx.session, &ctx.turn, &ctx.call_id);
    let budget = &ctx.turn.full_suite_budget;
    (budget.reserved_for(&owner) || budget.started_for(&owner)).then_some(owner)
}

pub(crate) async fn acquire_execution_resources(
    ctx: &ToolCtx,
    command: &[String],
    cwd: Option<&std::path::Path>,
    prepared_launch: Option<(&[String], &std::collections::HashMap<String, String>)>,
) -> Result<Option<crate::validation_resources::ValidationResourceLease>, String> {
    if policy_attempt_owner(ctx).is_none() {
        return Ok(None);
    }
    let Some(cwd) = cwd else { return Ok(None); };
    crate::validation_resources::acquire_python_test_resource(command, cwd, prepared_launch).await
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ValidationAdmissionError {
    #[error("validation root turn is no longer active")]
    InactiveRoot,
    #[error("validation belongs to a different root turn")]
    DifferentRoot,
    #[error("{0}")]
    Other(String),
}

impl From<String> for ValidationAdmissionError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Checkpoint consumption before launch. Only proven nonexecution permits retry.
pub(crate) async fn begin_policy_attempt(ctx: &ToolCtx) -> Result<(), ValidationAdmissionError> {
    let Some(owner) = policy_attempt_owner(ctx) else { return Ok(()); };
    let budget = &ctx.turn.full_suite_budget;
    let checkpoint = budget.owned_checkpoint_guard().await;
    if budget.started_for(&owner) {
        return Err(ValidationAdmissionError::Other("Validation already crossed the possible-start boundary for this call; retain its result or resume its live process instead of relaunching.".into()));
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
    persist_policy_settlement(
        session, turn, call_id, "failed to persist the validation attempt as not spawned",
    ).await;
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
        persist_policy_settlement(
            session, turn, call_id, "failed to persist confirmed validation interruption",
        ).await;
    }
}

/// Unlike launch admission, settlement must correct the local copy even if the root is unavailable.
async fn persist_policy_settlement(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
    call_id: &str,
    failure: &'static str,
) {
    let root_result = session.services.agent_control.persist_root_validation_checkpoint(turn).await
        .map_err(|error| error.to_string());
    let local_result = persist_local_policy_checkpoint(session, turn).await;
    for error in [root_result, local_result].into_iter().filter_map(Result::err) {
        tracing::warn!(%error, %call_id, "{failure}");
    }
}

async fn persist_policy_checkpoint(
    session: &Session,
    turn: &std::sync::Arc<TurnContext>,
) -> Result<(), ValidationAdmissionError> {
    session.services.agent_control.persist_root_validation_checkpoint(turn).await?;
    persist_local_policy_checkpoint(session, turn).await.map_err(Into::into)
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
