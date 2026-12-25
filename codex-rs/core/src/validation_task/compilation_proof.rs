//! Owns turning a successful check into reusable validation evidence.

use codex_code_mode::command_outcome::DependencyCoverage;
use codex_code_mode::command_outcome::ValidationReceiptStatus;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::compilation_inputs::compilation_reuse_fingerprints;
use super::reservation_owner;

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
                Err(error) => tracing::warn!(target: super::LOG_TARGET, %error, "native validation proof was not retained for the assigned attempt"),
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
            tracing::warn!(target: super::LOG_TARGET, %error, "cannot bind parent workload to active attempts");
            Vec::new()
        }
    }
}
