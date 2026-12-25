//! Reconcile retained validation evidence with the plan at settlement and stop boundaries.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::TurnExecutionControl;
use super::ObligationPrerequisites;

pub(crate) async fn load_plan_validation_receipt(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    artifact_id: &str,
) -> Result<codex_agent_task_store::NativeCommandResult, crate::tools::command_output_artifact::DurableReceiptLoadError> {
    let value = crate::tools::command_output_artifact::load_durable_receipt_checked(
        turn.config.codex_home.as_path(),
        &session.thread_id().to_string(),
        artifact_id,
    ).await?;
    serde_json::from_value(value)
        .map_err(|_| crate::tools::command_output_artifact::DurableReceiptLoadError::Incompatible)
}

pub(crate) async fn verify_plan_validation_receipt(
    turn: &crate::session::turn_context::TurnContext,
    proof: &codex_agent_task_store::NativeCommandResult,
    argv: &[String],
) -> Result<(), &'static str> {
    let Some(environment) = turn.environments.primary() else {
        return Err("local execution environment unavailable");
    };
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    proof.verify_current(argv, environment.native_cwd().as_path(), turn.config.cwd.as_path(), Some(&sandbox)).await
}

impl crate::session::Session {
    /// Registration, publication and live settlement use the same root and checkout.
    pub(crate) fn plan_worker_owner(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Result<(Arc<codex_agent_task_store::LocalAgentTaskStore>, String, std::path::PathBuf), &'static str> {
        let control = &self.services.agent_control;
        let coordinator = control.task_coordinator();
        let root = control.session_id().to_string();
        if turn.session_source.is_non_root_agent()
            || coordinator.root_session_id().as_deref() != Some(root.as_str())
        {
            return Err("worker proof requires this root's durable task store");
        }
        let store = coordinator.store().ok_or("worker proof requires initialized durable coordination")?;
        let cwd = turn.environments.primary().ok_or("worker proof requires a local root workspace")?
            .native_cwd().to_path_buf();
        let repository = codex_git_utils::get_git_repo_root(&cwd).unwrap_or(cwd);
        Ok((store, root, repository))
    }
}

pub(crate) async fn observe_plan_validation(
    session: &crate::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    plan: &mut crate::plan_store::PlanExecutionSnapshot,
) {
    if plan.validation_receipts.is_empty() {
        return;
    }
    use codex_agent_task_store::StoreError;
    use codex_conversation::plan_store::PlanValidationEvidence;

    let receipts = Arc::clone(&plan.validation_receipts);
    let targets = receipts.iter().filter_map(|receipt| receipt.worker_target()).collect::<Vec<_>>();
    let workers = if targets.is_empty() {
        Ok(Default::default())
    } else {
        match session.plan_worker_owner(turn) {
            Ok((store, root, repository)) => store.observe_plan_worker_proofs(
                &root, &repository, &targets,
            ).await.map_err(|_| "worker proof store or repository unavailable"),
            Err(reason) => Err(reason),
        }
    };
    let mut observed = BTreeMap::new();
    for receipt in receipts.iter() {
        // One native observation per exact proof/workload at this decision. Do
        // not carry a positive result across decisions: the local edit counter
        // misses outside writers and the native file revision is not a checksum.
        let observation = match &receipt.evidence {
            PlanValidationEvidence::Command { artifact_id, argv } => {
                let key = (artifact_id.as_str(), argv.as_slice());
                if let Some(observation) = observed.get(&key) {
                    *observation
                } else {
                    let observation = match load_plan_validation_receipt(session, turn, artifact_id).await {
                        Ok(proof) => verify_plan_validation_receipt(turn, &proof, argv).await,
                        Err(error) => Err(error.model_reason()),
                    };
                    observed.insert(key, observation);
                    observation
                }
            }
            PlanValidationEvidence::Worker(proof) => match &workers {
                Err(reason) => Err(*reason),
                Ok(verified) => match verified.get(&proof.target) {
                    Some(Ok(current)) if current == proof.as_ref() => Ok(()),
                    Some(Ok(_)) => Err("worker receipt or source identity differs from the retained proof"),
                    Some(Err(StoreError::AttemptNotActive(_))) => Err("worker proof attempt was superseded"),
                    Some(Err(StoreError::DependencyBlocked { .. })) => Err("worker proof dependencies no longer verify"),
                    Some(Err(StoreError::CriterionResultsInvalid(_))) => Err("worker proof source inspection no longer verifies"),
                    _ => Err("worker proof could not be confirmed for the current assignment and workspace"),
                },
            },
            PlanValidationEvidence::InvalidBinding => Err("retained proof does not match the inventory policy"),
        };
        if let Err(reason) = observation {
            plan.reopen_stale_validation(receipt);
            plan.stale_validation_reasons.insert(receipt.obligation_id.clone(), reason);
            if reason == codex_agent_task_store::NativeCommandResult::REVISION_MISMATCH {
                plan.changed_validation_dependencies.insert(receipt.obligation_id.clone());
            }
        }
    }
}

impl TurnExecutionControl {
    pub(crate) fn with_active_plan(
        mut self,
        plan: Option<crate::plan_store::PlanExecutionSnapshot>,
    ) -> Self {
        self.refresh_plan(plan);
        self.plan_updated_since_input = false;
        self
    }

    /// Called at the settlement boundary, after publication tasks have settled.
    /// Tool observation ordinals never choose the authoritative checklist.
    pub(crate) fn refresh_plan(&mut self, plan: Option<crate::plan_store::PlanExecutionSnapshot>) {
        if self.plan != plan {
            self.plan_revision = self.plan_revision.saturating_add(1);
            // Explanation-only edits do not make an inherited checklist current.
            if self.plan.as_ref().map(|plan| &plan.progress_revision)
                != plan.as_ref().map(|plan| &plan.progress_revision)
            {
                self.plan_updated_since_input = plan.is_some();
            }
        }
        self.plan = plan;
    }

    pub(crate) async fn refresh_plan_for_settlement(
        &mut self,
        session: &crate::session::Session,
        turn: &crate::session::turn_context::TurnContext,
        mut plan: Option<crate::plan_store::PlanExecutionSnapshot>,
        completion_possible: bool,
    ) {
        if let Some(current) = plan.as_mut() {
            let reports_blocker = !current.validation_receipts.is_empty()
                && turn.extension_data.get::<ObligationPrerequisites>().is_some_and(|owner| {
                    owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).report.is_some()
                });
            if completion_possible || reports_blocker {
                observe_plan_validation(session, turn, current).await;
            } else if let Some(previous) = self.plan.as_ref()
                && !previous.stale_validation_ids.is_empty()
            {
                // Nonterminal continuations need no new filesystem reads. Keep
                // observed debt for the same claim until the next live decision.
                let receipts = Arc::clone(&current.validation_receipts);
                for receipt in receipts.iter().filter(|receipt| {
                    previous.stale_validation_ids.contains(&receipt.obligation_id)
                        && previous.validation_receipts.contains(receipt)
                }) {
                    current.reopen_stale_validation(receipt);
                    if previous.changed_validation_dependencies.contains(&receipt.obligation_id) {
                        current.changed_validation_dependencies.insert(receipt.obligation_id.clone());
                    }
                    if let Some(reason) = previous.stale_validation_reasons.get(&receipt.obligation_id) {
                        current.stale_validation_reasons.insert(receipt.obligation_id.clone(), reason);
                    }
                }
            }
        }
        self.refresh_plan(plan);
    }


    /// Owner-derived checklist accounting only, never proof of task completion.
    pub(crate) fn plan_completed(&self) -> bool {
        self.plan_updated_since_input
            && self
                .plan
                .as_ref()
                .is_some_and(|plan| plan.has_steps && plan.obligations.unresolved.is_empty())
    }

    pub(crate) fn unresolved_plan(&self) -> Option<&crate::plan_store::PlanExecutionSnapshot> {
        // Task debt survives resume and steering even without a plan edit.
        self.plan
            .as_ref()
            .filter(|plan| !plan.obligations.unresolved.is_empty())
    }

    pub(crate) fn plan_snapshot(&self) -> Option<&crate::plan_store::PlanExecutionSnapshot> {
        self.plan.as_ref()
    }

}
