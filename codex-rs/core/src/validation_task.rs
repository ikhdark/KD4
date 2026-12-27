//! Per-turn validation mode policy.

mod attempt;
mod compilation_inputs;
mod compilation_proof;
mod failure_excerpt;
mod policy_refusal;
pub(crate) use compilation_inputs::compilation_input_fingerprints;

use codex_command_analysis::command_preflight::LaunchRefusal;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
pub(crate) use attempt::acquire_execution_resources;
pub(crate) use attempt::begin_policy_attempt;
pub(crate) use attempt::policy_attempt_interrupted;
pub(crate) use attempt::policy_attempt_not_started;
pub(crate) use compilation_proof::ExecCompilationProof;
pub(crate) use compilation_proof::ExecValidationOwner;
pub(crate) use compilation_proof::NativeValidationTarget;
pub(crate) use compilation_proof::is_compilation_evidence_reuse;
pub(crate) use compilation_proof::native_validation_targets;
pub(crate) use compilation_proof::retain_compilation_success;
pub(crate) use compilation_proof::retain_exec_compilation;
pub(crate) use failure_excerpt::validation_diagnostic_range;
pub(crate) use policy_refusal::policy_refusal;
use compilation_inputs::compilation_reuse_fingerprints;
use compilation_inputs::node_syntax_receipt_inputs;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
    // The build of a program that is already up to date.
    names_current_program: bool,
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
    let before_observation = turn.full_suite_budget.compilation_edit_clock();
    let observed_at = std::time::SystemTime::now();
    let mut raw_inputs = None;
    let receipt_inputs = if classification == Class::TargetedCompilation
        && turn.file_system_sandbox_policy().has_full_disk_read_access()
    {
        node_syntax_receipt_inputs(command, cwd, environment, fs).await
    } else { None };
    let revision = if let Some(named) = receipt_inputs {
        let (fingerprints, bytes) = compilation_reuse_fingerprints(fs, &named).await;
        raw_inputs = Some(bytes);
        // A fresh command receipt still requires both named inputs. These
        // fingerprints do not close Node startup: an unset OPENSSL_CONF can
        // select default configuration and its dependencies, and supported
        // behavior for an empty value is build-dependent. Never use this
        // binding to skip a Node command.
        let all_named_observed = named.iter().all(|path| fingerprints.contains_key(path));
        // The last entry keeps the scope equal to the one that earlier builds recorded.
        let scope = serde_json::json!([environment_id, execution_scope, command, {"permissions": {"type": "disabled"}}]).to_string();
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
    let permit = match turn.full_suite_budget.reserve_policy(
        reservation_owner(session, turn, call_id),
        serde_json::json!([execution_scope, selection]).to_string(), revision,
        classification == Class::TargetedCompilation,
        allow_interruption_retry.then_some(command),
    ) {
        Ok(permit) => permit,
        // It compiles nothing, so it repeats no earlier check.
        Err(LaunchRefusal::AlreadyAdmitted) if names_current_program => return Ok(None),
        Err(refusal) => return Err(Box::new(policy_refusal(turn, refusal.reason()))),
    };
    if classification == Class::TargetedCompilation
        && allow_native_analysis && environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
    {
        if let Some(binding) = codex_protocol::validation::NativeValidation::parse(command)
            && !matches!(binding, codex_protocol::validation::NativeValidation::Syntax(_))
            && turn.file_system_sandbox_policy().has_full_disk_read_access()
            && let Some(named) = codex_agent_task_store::NativeCommandResult::project_operands(
                command, fs, turn.config.cwd.as_path(),
            ).await
        {
            let named = named.into_iter().collect::<Vec<_>>();
            let (hashes, _) = compilation_reuse_fingerprints(fs, &named).await;
            if hashes.len() == named.len() {
                permit.bind_project_receipt(command, environment_id, before_observation, hashes);
            }
        }
        crate::tools::handlers::workspace::compilation::remember(turn, call_id, observed_at, raw_inputs);
    }
    Ok(Some(permit))
}

pub(crate) fn reservation_owner(session: &Session, turn: &TurnContext, call: &str) -> String {
    format!("{}:{}:{call}", session.thread_id(), turn.sub_id)
}
